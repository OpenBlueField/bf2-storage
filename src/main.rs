//! bf2-storage -- storage emulation for BlueField-2 DPUs, without SNAP.
//!
//! One binary: `bf2-storage daemon` presents emulated storage controllers to
//! the host (run by systemd on the DPU); every other command configures or
//! inspects it.

mod backend;
mod config;
mod control;
mod daemon;
mod mlx5;
mod nvme;
mod store;
mod trace;
mod units;
mod volume;
mod yaml;

use std::process::ExitCode;

const USAGE: &str = "\
bf2-storage -- NVMe storage emulation for BlueField-2 DPUs

USAGE:
    bf2-storage <COMMAND> [OPTIONS]

COMMANDS:
    daemon               Run the emulation (see `daemon --help`)
    config check [FILE]  Check a config file and show what it sets up
                         (default /etc/bf2-storage/config.yaml)
    backends             List the volume types and their settings
    functions            NVMe functions the firmware emulates

  These talk to the running daemon:
    status               Functions, controller state and namespaces
    volume list
    volume create NAME TYPE [KEY=VALUE ...]
                         Open a volume, e.g. `volume create scratch ram size=8G`
    volume rm NAME
    attach VOLUME [FUNCTION] [--nsid N]
                         Make a volume a namespace; the host sees it at once
    detach VOLUME        (or: detach FUNCTION --nsid N)
    config save [FILE]   Write the running state to the config file
    config reload        Apply the config file again (also: SIGHUP)
    stats [--interval S] I/O counters per namespace, or rates every S seconds
    trace [--admin] [FUNCTION]
                         Live log of the host's NVMe commands (Ctrl-C ends)

  Changes made with volume/attach/detach last until the daemon stops; `config
  save` keeps them.

OPTIONS:
    -h, --help           Show this help
    -V, --version        Show version
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = match args.first().map(String::as_str) {
        None | Some("-h") | Some("--help") | Some("help") => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Some("-V") | Some("--version") => {
            println!("bf2-storage {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Some(c) => c,
    };

    let rest = &args[1..];
    let result = match cmd {
        "config" => cmd_config(rest),
        "backends" => cmd_backends(),
        "daemon" => daemon::run(rest),
        "functions" => cmd_functions(rest),
        "status" | "volume" | "attach" | "detach" | "stats" | "trace" => {
            if rest.iter().any(|a| a == "-h" || a == "--help") {
                print!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            control::request(&args)
        }
        other => Err(format!("unknown command `{other}`\n\nTry `bf2-storage --help`.")),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("bf2-storage: error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_config(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("check") => {
            let path = match &args[1..] {
                [] => config::DEFAULT_PATH,
                [p] => p.as_str(),
                _ => return Err("usage: bf2-storage config check [FILE]".into()),
            };
            config_check(path)
        }
        Some("save") | Some("reload") => {
            let mut req = vec!["config".to_string()];
            req.extend(args.iter().cloned());
            control::request(&req)
        }
        _ => Err("usage: bf2-storage config check [FILE] | config save [FILE] | config reload".into()),
    }
}

fn config_check(path: &str) -> Result<(), String> {
    let c = config::load(path)?;
    let machine_id = std::fs::read_to_string("/etc/machine-id").ok();
    println!("{path}: OK");

    let name_width = c.volumes.iter().map(|v| v.name.len()).max().unwrap_or(0).max(8);
    let describe = |name: &str| -> String {
        let v = c.volume(name).expect("attachments refer to known volumes");
        let settings: Vec<String> = v.params.iter().map(|(k, v)| format!("{k}={v}")).collect();
        format!("{name:<name_width$}  {:<6} {}", v.params.kind().name, settings.join(" "))
    };

    for f in &c.functions {
        let id = f.identity(machine_id.as_deref())?;
        let derived = if f.serial.is_none() { "  (derived from this machine's /etc/machine-id)" } else { "" };
        println!();
        println!("{}", f.name);
        println!("  model     {}", id.model);
        println!("  serial    {}{derived}", id.serial);
        println!("  firmware  {}", id.firmware);
        println!("  subnqn    {}", id.subnqn);
        let mut attached: Vec<_> = c.attached_to(&f.name).collect();
        attached.sort_by_key(|a| a.nsid);
        if attached.is_empty() {
            println!("  (no namespaces)");
        }
        for a in attached {
            println!("  nsid {:<4} {}", a.nsid, describe(&a.volume));
        }
    }

    let loose: Vec<_> =
        c.volumes.iter().filter(|v| !c.attachments.iter().any(|a| a.volume == v.name)).collect();
    if !loose.is_empty() {
        println!();
        println!("not attached");
        for v in loose {
            println!("  {}", describe(&v.name));
        }
    }
    Ok(())
}

/// Asks the firmware directly, so it works with or without the daemon.
fn cmd_functions(args: &[String]) -> Result<(), String> {
    let device = match args {
        [] => "mlx5_0",
        [flag, d] if flag == "--device" => d.as_str(),
        _ => return Err("usage: bf2-storage functions [--device NAME]".into()),
    };
    let ctx = mlx5::Context::open(device)?;
    let fns = nvme::fw::nvme_functions(&ctx)?;
    if fns.is_empty() {
        println!("the firmware emulates no NVMe function (mlxconfig NVME_EMULATION_ENABLE / _NUM_PF)");
    } else {
        println!("{:<9} {:<10} VHCA", "FUNCTION", "HOST PCI");
        for (i, f) in fns.iter().enumerate() {
            println!("{:<9} {:<10} {}", format!("nvme{i}"), f.host_address(), f.vhca_id);
        }
    }
    Ok(())
}

fn cmd_backends() -> Result<(), String> {
    for (i, k) in backend::KINDS.iter().enumerate() {
        if i > 0 {
            println!();
        }
        println!("{:<10}{}", k.name, k.summary);
        for p in k.params.iter().chain(backend::COMMON_PARAMS) {
            let need = if p.required { "required" } else { "optional" };
            println!("    {:<12}{need}  {}", p.name, p.help);
        }
    }
    Ok(())
}
