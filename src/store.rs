//! What the daemon serves: its functions, the volumes it has open, and which
//! volume is which namespace. Startup, `config reload` (and SIGHUP) and the
//! control commands all change it through here, so the running state and what
//! `config save` writes always agree.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::backend::Params;
use crate::config::{self, Attachment, Config, VolumeSpec};
use crate::nvme::controller::{Shared, MAX_NSID};
use crate::volume::Volume;

pub struct Function {
    /// As configured: what `config save` writes.
    pub config: config::Function,
    pub shared: Arc<Shared>,
    /// The identity settings in the file differ from the running ones.
    pub restart_needed: bool,
}

pub struct Vol {
    pub params: Params,
    pub volume: Arc<Volume>,
    /// (function, nsid)
    pub attached: Option<(String, u32)>,
}

#[derive(Default)]
pub struct Store {
    pub functions: Vec<Function>,
    pub volumes: BTreeMap<String, Vol>,
}

impl Store {
    pub fn add_function(&mut self, config: config::Function, shared: Arc<Shared>) {
        self.functions.push(Function { config, shared, restart_needed: false });
    }

    fn function(&self, name: &str) -> Result<&Function, String> {
        self.functions.iter().find(|f| f.config.name == name).ok_or_else(|| {
            let names: Vec<_> = self.functions.iter().map(|f| f.config.name.as_str()).collect();
            format!("no function `{name}` (the daemon serves: {})", names.join(", "))
        })
    }

    pub fn create_volume(&mut self, name: &str, params: Params) -> Result<(), String> {
        config::valid_volume_name(name)?;
        if self.volumes.contains_key(name) {
            return Err(format!("volume `{name}` already exists"));
        }
        let volume = Arc::new(Volume::open(name, params.clone())?);
        self.volumes.insert(name.to_string(), Vol { params, volume, attached: None });
        Ok(())
    }

    pub fn remove_volume(&mut self, name: &str) -> Result<(), String> {
        let v = self.volumes.get(name).ok_or_else(|| format!("no volume `{name}`"))?;
        if let Some((f, nsid)) = &v.attached {
            return Err(format!("volume `{name}` is attached ({f} nsid {nsid}); detach it first"));
        }
        let v = self.volumes.remove(name).expect("checked above");
        v.volume.flush().map_err(|e| format!("volume `{name}`: flush failed: {e:?}"))?;
        Ok(())
    }

    /// Attach a volume; `function` defaults to the first one, `nsid` to the
    /// lowest free. Returns (function, nsid).
    pub fn attach(&mut self, volume: &str, function: Option<&str>, nsid: Option<u32>) -> Result<(String, u32), String> {
        let fname = match function {
            Some(f) => f.to_string(),
            None => self.functions.first().ok_or("the daemon serves no function")?.config.name.clone(),
        };
        let shared = self.function(&fname)?.shared.clone();
        let v = self.volumes.get(volume).ok_or_else(|| format!("no volume `{volume}`"))?;
        if let Some((f, n)) = &v.attached {
            return Err(format!("volume `{volume}` is already attached ({f} nsid {n})"));
        }
        let nsid = match nsid {
            Some(n) => n,
            None => {
                let used = shared.nsids();
                (1..=MAX_NSID).find(|n| !used.contains(n)).ok_or_else(|| format!("no free nsid on {fname}"))?
            }
        };
        shared.attach(nsid, v.volume.clone())?;
        self.volumes.get_mut(volume).expect("looked up above").attached = Some((fname.clone(), nsid));
        Ok((fname, nsid))
    }

    /// Detach a volume (by name) from its function. Returns (function, nsid).
    pub fn detach(&mut self, volume: &str) -> Result<(String, u32), String> {
        let v = self.volumes.get_mut(volume).ok_or_else(|| format!("no volume `{volume}`"))?;
        let (fname, nsid) = v.attached.take().ok_or_else(|| format!("volume `{volume}` is not attached"))?;
        let volume = v.volume.clone();
        if let Ok(f) = self.function(&fname) {
            f.shared.detach(nsid);
        }
        volume.flush().map_err(|e| format!("volume `{}`: flush failed: {e:?}", volume.name()))?;
        Ok((fname, nsid))
    }

    /// The volume attached as `nsid` on `function`.
    pub fn volume_at(&self, function: &str, nsid: u32) -> Result<String, String> {
        self.function(function)?;
        self.volumes
            .iter()
            .find(|(_, v)| v.attached.as_ref().is_some_and(|(f, n)| f == function && *n == nsid))
            .map(|(name, _)| name.clone())
            .ok_or_else(|| format!("nothing is attached as nsid {nsid} on {function}"))
    }

    /// The running state as a configuration.
    pub fn to_config(&self) -> Config {
        let mut attachments: Vec<Attachment> = self
            .volumes
            .iter()
            .filter_map(|(name, v)| {
                v.attached.as_ref().map(|(f, nsid)| Attachment { volume: name.clone(), function: f.clone(), nsid: *nsid })
            })
            .collect();
        attachments.sort_by(|a, b| (&a.function, a.nsid).cmp(&(&b.function, b.nsid)));
        Config {
            functions: self.functions.iter().map(|f| f.config.clone()).collect(),
            volumes: self
                .volumes
                .iter()
                .map(|(name, v)| VolumeSpec { name: name.clone(), params: v.params.clone() })
                .collect(),
            attachments,
        }
    }

    /// Make the running state match `cfg` with as few changes as possible:
    /// volumes whose settings are unchanged stay open and attached. Returns
    /// what changed; errors are listed too, and the rest is still applied.
    pub fn apply(&mut self, cfg: &Config) -> (Vec<String>, Vec<String>) {
        let (mut done, mut errors) = (Vec::new(), Vec::new());

        for f in &cfg.functions {
            match self.functions.iter_mut().find(|x| x.config.name == f.name) {
                Some(x) => {
                    if x.config != *f {
                        x.config = f.clone();
                        x.restart_needed = true;
                        done.push(format!(
                            "{}: identity settings changed; the host sees them after a daemon restart",
                            f.name
                        ));
                    }
                }
                None => errors.push(format!("{}: not served; adding a function needs a daemon restart", f.name)),
            }
        }

        let wanted = |name: &str| cfg.volume(name).map(|v| &v.params);
        let target = |name: &str| {
            cfg.attachments.iter().find(|a| a.volume == name).map(|a| (a.function.clone(), a.nsid))
        };

        // 1. Detach what moves, goes away, or changes settings.
        let names: Vec<String> = self.volumes.keys().cloned().collect();
        for name in &names {
            let v = &self.volumes[name];
            let keep = wanted(name) == Some(&v.params) && target(name) == v.attached;
            if v.attached.is_some() && !keep {
                match self.detach(name) {
                    Ok((f, n)) => done.push(format!("detached `{name}` ({f} nsid {n})")),
                    Err(e) => errors.push(e),
                }
            }
        }
        // 2. Close volumes that go away or change settings.
        for name in &names {
            if wanted(name) != Some(&self.volumes[name].params) {
                match self.remove_volume(name) {
                    Ok(()) => done.push(format!("removed volume `{name}`")),
                    Err(e) => errors.push(e),
                }
            }
        }
        // 3. Open new ones (and the changed ones again).
        for spec in &cfg.volumes {
            if !self.volumes.contains_key(&spec.name) {
                match self.create_volume(&spec.name, spec.params.clone()) {
                    Ok(()) => done.push(format!("opened volume `{}` ({})", spec.name, spec.params.kind().name)),
                    Err(e) => errors.push(e),
                }
            }
        }
        // 4. Attach.
        for a in &cfg.attachments {
            let Some(v) = self.volumes.get(&a.volume) else { continue };
            if v.attached.is_some() {
                continue;
            }
            match self.attach(&a.volume, Some(&a.function), Some(a.nsid)) {
                Ok((f, n)) => done.push(format!("attached `{}` as {f} nsid {n}", a.volume)),
                Err(e) => errors.push(format!("attach `{}`: {e}", a.volume)),
            }
        }
        (done, errors)
    }
}
