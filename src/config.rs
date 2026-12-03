//! The configuration file: which functions to present, with which identity,
//! which volumes exist, and where each one is attached.
//!
//! ```yaml
//! functions:
//!   nvme0:
//!     model: BF2 Storage
//!
//! volumes:
//!   vm1:
//!     type: file
//!     path: /srv/vm1.img
//!     size: 64G
//!
//! attach:
//!   - volume: vm1
//!     function: nvme0
//!     nsid: 1
//! ```
//!
//! Everything under a volume except `type` is handed to that backend type as a
//! setting, so a new backend needs no change here.

use std::collections::BTreeMap;

use crate::backend::Params;
use crate::nvme::identify::{check_text, Identity, FIRMWARE_LEN, MODEL_LEN, NQN_LEN, SERIAL_LEN};
use crate::yaml::{self, Value};

pub const DEFAULT_PATH: &str = "/etc/bf2-storage/config.yaml";

/// Highest namespace id we hand out; also the NN we advertise.
pub const MAX_NSID: u32 = 1024;

#[derive(Debug)]
pub struct Config {
    /// Every function that is configured or has something attached, by name.
    pub functions: Vec<Function>,
    pub volumes: Vec<VolumeSpec>,
    /// In file order, every `nsid` filled in.
    pub attachments: Vec<Attachment>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Function {
    pub name: String,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub firmware: Option<String>,
    pub subnqn: Option<String>,
}

impl Function {
    pub fn identity(&self, machine_id: Option<&str>) -> Result<Identity, String> {
        Identity::resolve(
            &self.name,
            self.model.as_deref(),
            self.serial.as_deref(),
            self.firmware.as_deref(),
            self.subnqn.as_deref(),
            machine_id,
        )
        .map_err(|e| format!("function `{}`: {e}", self.name))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct VolumeSpec {
    pub name: String,
    pub params: Params,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    pub volume: String,
    pub function: String,
    pub nsid: u32,
}

impl Config {
    pub fn volume(&self, name: &str) -> Option<&VolumeSpec> {
        self.volumes.iter().find(|v| v.name == name)
    }

    pub fn attached_to<'a>(&'a self, function: &'a str) -> impl Iterator<Item = &'a Attachment> {
        self.attachments.iter().filter(move |a| a.function == function)
    }
}

pub fn load(path: &str) -> Result<Config, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    parse(&text).map_err(|e| format!("{path}: {e}"))
}

pub fn parse(text: &str) -> Result<Config, String> {
    let root = yaml::parse(text)?;
    let mut functions: Vec<Function> = Vec::new();
    let mut volumes = Vec::new();
    let mut attach_value = None;

    for (key, value) in entries(&root, "the file")? {
        match key.as_str() {
            "functions" => {
                for (name, body) in entries(value, "`functions`")? {
                    functions.push(function(name, body)?);
                }
            }
            "volumes" => {
                for (name, body) in entries(value, "`volumes`")? {
                    volumes.push(volume(name, body)?);
                }
            }
            "attach" => attach_value = Some(value),
            other => {
                return Err(format!(
                    "line {}: unknown section `{other}` (expected functions, volumes, attach)",
                    value.line()
                ))
            }
        }
    }

    let attachments = match attach_value {
        Some(v) => attachments(v, &volumes)?,
        None => Vec::new(),
    };
    for a in &attachments {
        if !functions.iter().any(|f| f.name == a.function) {
            functions.push(Function { name: a.function.clone(), ..Default::default() });
        }
    }
    Ok(Config { functions, volumes, attachments })
}

/// The entries of a mapping; an empty section (`volumes:`) is an empty mapping.
fn entries<'a>(v: &'a Value, what: &str) -> Result<&'a [(String, Value)], String> {
    match v {
        Value::Map(e, _) => Ok(e),
        Value::Null(_) => Ok(&[]),
        other => Err(format!("line {}: {what} should be `key: value` lines, not {}", other.line(), other.kind())),
    }
}

fn scalar<'a>(v: &'a Value, what: &str) -> Result<&'a str, String> {
    match v {
        Value::Scalar(s, _) => Ok(s),
        other => Err(format!("line {}: {what} should be a single value, not {}", other.line(), other.kind())),
    }
}

fn check_function_name(name: &str, line: usize) -> Result<(), String> {
    if name.strip_prefix("virtio-blk").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) {
        return Err(format!("line {line}: `{name}`: virtio-blk functions are not supported yet"));
    }
    match name.strip_prefix("nvme") {
        Some(n) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => Ok(()),
        _ => Err(format!("line {line}: `{name}` is not a function name (expected nvme0, nvme1, ...)")),
    }
}

fn function(name: &str, body: &Value) -> Result<Function, String> {
    check_function_name(name, body.line())?;
    let mut f = Function { name: name.to_string(), ..Default::default() };
    for (key, value) in entries(body, &format!("function `{name}`"))? {
        let s = scalar(value, &format!("`{key}`"))?.to_string();
        let (slot, max) = match key.as_str() {
            "model" => (&mut f.model, MODEL_LEN),
            "serial" => (&mut f.serial, SERIAL_LEN),
            "firmware" => (&mut f.firmware, FIRMWARE_LEN),
            "subnqn" => (&mut f.subnqn, NQN_LEN),
            other => {
                return Err(format!(
                    "line {}: function `{name}` has no setting `{other}` (it has: model, serial, firmware, subnqn)",
                    value.line()
                ))
            }
        };
        check_text(key, &s, max).map_err(|e| format!("line {}: {e}", value.line()))?;
        *slot = Some(s);
    }
    Ok(f)
}

pub fn valid_volume_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 32
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        && !name.starts_with(['-', '.']);
    if ok {
        Ok(())
    } else {
        Err(format!("volume name `{name}`: use 1-32 of A-Z a-z 0-9 - _ . (not starting with - or .)"))
    }
}

fn check_volume_name(name: &str, line: usize) -> Result<(), String> {
    valid_volume_name(name).map_err(|e| format!("line {line}: {e}"))
}

fn volume(name: &str, body: &Value) -> Result<VolumeSpec, String> {
    check_volume_name(name, body.line())?;
    let mut kind = None;
    let mut values = BTreeMap::new();
    for (key, value) in entries(body, &format!("volume `{name}`"))? {
        let s = scalar(value, &format!("`{key}`"))?.to_string();
        if key == "type" {
            kind = Some(s);
        } else {
            values.insert(key.clone(), s);
        }
    }
    let kind = kind.ok_or_else(|| format!("line {}: volume `{name}` needs a `type`", body.line()))?;
    let params = Params::new(&kind, values).map_err(|e| format!("line {}: volume `{name}`: {e}", body.line()))?;
    Ok(VolumeSpec { name: name.to_string(), params })
}

fn attachments(v: &Value, volumes: &[VolumeSpec]) -> Result<Vec<Attachment>, String> {
    let items = match v {
        Value::Seq(items, _) => items.as_slice(),
        Value::Null(_) => &[],
        other => return Err(format!("line {}: `attach` should be a list (`- volume: ...`)", other.line())),
    };

    // (volume, function, nsid if given, line)
    let mut wanted: Vec<(String, String, Option<u32>, usize)> = Vec::new();
    for item in items {
        let line = item.line();
        let (mut vol, mut func, mut nsid) = (None, None, None);
        for (key, value) in entries(item, "an `attach` entry")? {
            let s = scalar(value, &format!("`{key}`"))?;
            match key.as_str() {
                "volume" => vol = Some(s.to_string()),
                "function" => func = Some(s.to_string()),
                "nsid" => {
                    let n: u32 = s
                        .parse()
                        .ok()
                        .filter(|n| (1..=MAX_NSID).contains(n))
                        .ok_or_else(|| format!("line {}: nsid `{s}` is not 1..={MAX_NSID}", value.line()))?;
                    nsid = Some(n);
                }
                other => {
                    return Err(format!(
                        "line {}: an `attach` entry has no setting `{other}` (it has: volume, function, nsid)",
                        value.line()
                    ))
                }
            }
        }
        let vol = vol.ok_or_else(|| format!("line {line}: `attach` entry without `volume`"))?;
        if !volumes.iter().any(|v| v.name == vol) {
            return Err(format!("line {line}: no volume named `{vol}`"));
        }
        if wanted.iter().any(|w| w.0 == vol) {
            return Err(format!("line {line}: volume `{vol}` is attached twice"));
        }
        let func = func.unwrap_or_else(|| "nvme0".to_string());
        check_function_name(&func, line)?;
        if let Some(n) = nsid {
            if wanted.iter().any(|w| w.1 == func && w.2 == Some(n)) {
                return Err(format!("line {line}: nsid {n} on `{func}` is used twice"));
            }
        }
        wanted.push((vol, func, nsid, line));
    }

    // Entries without an nsid get the lowest free one on their function, after
    // the explicit ones are placed, so an explicit nsid is never taken.
    let mut out: Vec<Attachment> = Vec::new();
    for (i, (vol, func, nsid, line)) in wanted.iter().enumerate() {
        let nsid = match nsid {
            Some(n) => *n,
            None => (1..=MAX_NSID)
                .find(|n| {
                    !wanted.iter().any(|w| w.1 == *func && w.2 == Some(*n))
                        && !out[..i].iter().any(|a| a.function == *func && a.nsid == *n)
                })
                .ok_or_else(|| format!("line {line}: no free nsid left on `{func}`"))?,
        };
        out.push(Attachment { volume: vol.clone(), function: func.clone(), nsid });
    }
    Ok(out)
}

/// The configuration as YAML, the way `config save` writes it.
pub fn to_yaml(c: &Config, header: &str) -> String {
    let mut out = String::new();
    for line in header.lines() {
        out += &format!("# {line}\n").replace("# \n", "#\n");
    }
    out += "\nfunctions:\n";
    for f in &c.functions {
        out += &format!("  {}:", f.name);
        let settings =
            [("model", &f.model), ("serial", &f.serial), ("firmware", &f.firmware), ("subnqn", &f.subnqn)];
        if settings.iter().all(|(_, v)| v.is_none()) {
            out += " {}\n";
        } else {
            out += "\n";
        }
        for (k, v) in settings {
            if let Some(v) = v {
                out += &format!("    {k}: {}\n", yaml_scalar(v));
            }
        }
    }
    out += "\nvolumes:";
    out += if c.volumes.is_empty() { " {}\n" } else { "\n" };
    for v in &c.volumes {
        out += &format!("  {}:\n    type: {}\n", v.name, v.params.kind().name);
        for (k, val) in v.params.iter() {
            out += &format!("    {k}: {}\n", yaml_scalar(val));
        }
    }
    out += "\nattach:";
    out += if c.attachments.is_empty() { " []\n" } else { "\n" };
    for a in &c.attachments {
        out += &format!("  - volume: {}\n    function: {}\n    nsid: {}\n", a.volume, a.function, a.nsid);
    }
    out
}

/// A value as a YAML scalar: plain when that reads back as the same string,
/// double-quoted otherwise.
fn yaml_scalar(s: &str) -> String {
    let plain_chars = s.bytes().all(|b| b.is_ascii_alphanumeric() || b" _./:+-=,()".contains(&b));
    let special = ["", "~", "null", "Null", "NULL", "true", "True", "TRUE", "false", "False", "FALSE", "yes", "no", "on", "off"];
    let plain = plain_chars
        && !special.contains(&s)
        && !s.starts_with([' ', '-', ':', ',', '.'])
        && !s.ends_with([' ', ':'])
        && !s.contains(": ");
    if plain {
        return s.to_string();
    }
    let mut q = String::from("\"");
    for ch in s.chars() {
        match ch {
            '"' => q += "\\\"",
            '\\' => q += "\\\\",
            c if (c as u32) < 0x20 || c as u32 == 0x7f => q += &format!("\\x{:02x}", c as u32),
            c => q.push(c),
        }
    }
    q + "\""
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_yaml_reads_back_the_same() {
        let c = parse(
            "\
functions:
  nvme0:
    model: 'Lab: Disk \"1\"'
    serial: '-007'
    firmware: '1.10'
  nvme1: {}
volumes:
  a:
    type: ram
    size: 64M
  b:
    type: file
    path: '/data/odd name #1.img'
    size: 1G
    read_only: 'true'
attach:
  - volume: a
  - volume: b
    function: nvme1
    nsid: 7
",
        )
        .unwrap();
        let text = to_yaml(&c, "Written by a test.\n\nSecond line.");
        assert!(text.starts_with("# Written by a test.\n#\n# Second line.\n"));
        let back = parse(&text).unwrap_or_else(|e| panic!("{e}\n{text}"));
        assert_eq!(back.functions, c.functions);
        assert_eq!(back.volumes, c.volumes);
        assert_eq!(back.attachments, c.attachments);
        assert!(text.contains("model: \"Lab: Disk \\\"1\\\"\""), "{text}");
        assert!(text.contains("firmware: 1.10\n"), "{text}");
        assert_eq!(back.volume("b").unwrap().params.get("path"), Some("/data/odd name #1.img"));

        let empty = Config { functions: vec![], volumes: vec![], attachments: vec![] };
        let back = parse(&to_yaml(&empty, "")).unwrap();
        assert!(back.volumes.is_empty() && back.attachments.is_empty());
    }

    #[test]
    fn the_example_config_parses() {
        let c = parse(include_str!("../examples/config.yaml")).unwrap();
        assert!(!c.volumes.is_empty() && !c.attachments.is_empty());
        for f in &c.functions {
            f.identity(Some("0123456789abcdef")).unwrap();
        }
    }

    #[test]
    fn full_config() {
        let c = parse(
            "\
functions:
  nvme0:
    model: Lab Disk
    serial: LAB-0001
volumes:
  a:
    type: ram
    size: 64M
  b:
    type: file
    path: /srv/b.img
    size: 1G
    block_size: 4096
  c:
    type: ram
    size: 1M
attach:
  - volume: a
  - volume: b
    nsid: 1
  - volume: c
    function: nvme0
",
        )
        .unwrap();
        let ns: Vec<_> = c.attachments.iter().map(|a| (a.volume.as_str(), a.nsid)).collect();
        assert_eq!(ns, [("a", 2), ("b", 1), ("c", 3)]);
        let id = c.functions[0].identity(None).unwrap();
        assert_eq!((id.model.as_str(), id.serial.as_str()), ("Lab Disk", "LAB-0001"));
        assert_eq!(c.volume("b").unwrap().params.get("block_size"), Some("4096"));
    }

    #[test]
    fn functions_used_only_by_attach_are_implied() {
        let c = parse("volumes:\n  a:\n    type: ram\n    size: 1M\nattach:\n  - volume: a\n").unwrap();
        assert_eq!(c.functions.len(), 1);
        assert_eq!(c.functions[0].name, "nvme0");
        assert_eq!(c.attached_to("nvme0").count(), 1);
    }

    #[test]
    fn empty_file_is_an_empty_config() {
        let c = parse("# nothing yet\n").unwrap();
        assert!(c.functions.is_empty() && c.volumes.is_empty() && c.attachments.is_empty());
    }

    #[test]
    fn errors_name_the_line_and_the_problem() {
        let vol = "volumes:\n  a:\n    type: ram\n    size: 1M\n";
        for (src, needle) in [
            ("storage: 1\n", "unknown section"),
            ("functions:\n  disk0:\n", "not a function name"),
            ("functions:\n  virtio-blk0:\n", "not supported yet"),
            ("functions:\n  nvme0:\n    colour: red\n", "no setting `colour`"),
            ("functions:\n  nvme0:\n    serial: 123456789012345678901\n", "at most 20"),
            ("volumes:\n  a:\n    size: 1M\n", "needs a `type`"),
            ("volumes:\n  a:\n    type: tape\n", "unknown volume type"),
            ("volumes:\n  a:\n    type: ram\n", "needs `size`"),
            ("volumes:\n  a b:\n    type: ram\n", "volume name"),
            (&format!("{vol}attach:\n  - volume: x\n"), "no volume named `x`"),
            (&format!("{vol}attach:\n  - volume: a\n  - volume: a\n"), "attached twice"),
            (&format!("{vol}attach:\n  - volume: a\n    nsid: 0\n"), "not 1..="),
            (&format!("{vol}attach:\n  volume: a\n"), "should be a list"),
        ] {
            let e = parse(src).unwrap_err();
            assert!(e.contains(needle), "{src:?}: {e}");
            assert!(e.starts_with("line "), "{src:?}: no line number in `{e}`");
        }
    }
}
