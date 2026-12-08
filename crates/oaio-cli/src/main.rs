use std::env;

use anyhow::{Context, Result, anyhow, bail};
use oaio_core::{ControlKind, Device, ScanCtx, Settings, Value};
use oaio_drivers::create_default_drivers;
use oaio_drivers::plugin_loader::{PluginDriver, plugin_search_dirs};
use oaio_drivers::system_info::{PerfSampler, collect_pc_hardware_summary, collect_usb_topology};
use serde_json::json;

fn print_usage() {
    eprintln!(
        "Usage:
  open-aio-cli status [--json]
  open-aio-cli list [--json]
  open-aio-cli usb [--json]
  open-aio-cli profile list [--json]
  open-aio-cli profile apply <name>
  open-aio-cli profile save <name>
  open-aio-cli get <device-id-substring> <control-id>
  open-aio-cli set <device-id-substring> <control-id> <json-value>
  open-aio-cli plugins
  open-aio-cli latency [samples] [--json]"
    );
}

fn scan_all_devices(hid: &hidapi::HidApi) -> Result<Vec<Box<dyn Device>>> {
    let mut drivers = create_default_drivers()?;
    let mut ctx = ScanCtx { hid };
    let mut all = Vec::new();
    for drv in &mut drivers {
        all.extend(drv.scan(&mut ctx));
    }
    Ok(all)
}

fn find_device<'a>(
    devices: &'a mut [Box<dyn Device>],
    needle: &str,
) -> Result<&'a mut Box<dyn Device>> {
    let lower = needle.to_ascii_lowercase();
    if let Some(pos) = devices.iter().position(|d| d.info().id == needle) {
        return Ok(&mut devices[pos]);
    }
    if let Some(pos) = devices
        .iter()
        .position(|d| d.info().id.to_ascii_lowercase().contains(&lower))
    {
        return Ok(&mut devices[pos]);
    }
    if let Some(pos) = devices
        .iter()
        .position(|d| d.info().name.to_ascii_lowercase().contains(&lower))
    {
        return Ok(&mut devices[pos]);
    }
    bail!("no recognized device matched '{needle}'")
}

fn parse_cli_value(raw: &str) -> Result<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        return Ok(v);
    }
    let jv: serde_json::Value = serde_json::from_str(raw)
        .with_context(|| format!("invalid JSON value '{raw}' (expected Value enum JSON or JSON literal)"))?;
    match jv {
        serde_json::Value::Bool(b) => Ok(Value::Bool(b)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Value::Int(i))
            } else if let Some(f) = n.as_f64() {
                Ok(Value::Float(f))
            } else {
                Err(anyhow!("unsupported numeric literal '{raw}'"))
            }
        }
        serde_json::Value::String(s) => Ok(Value::Text(s)),
        _ => Err(anyhow!(
            "could not map JSON '{raw}' to oaio_core::Value (use tagged JSON e.g. {{\"Int\":1600}})"
        )),
    }
}

fn format_kind(kind: &ControlKind) -> String {
    match kind {
        ControlKind::Toggle => "Toggle".to_owned(),
        ControlKind::Slider {
            min,
            max,
            step,
            unit,
        } => {
            if unit.is_empty() {
                format!("Slider({min}..={max}, step {step})")
            } else {
                format!("Slider({min}..={max} {unit}, step {step})")
            }
        }
        ControlKind::Choice { options } => {
            let vals: Vec<&str> = options.iter().map(|(v, _)| v.as_str()).collect();
            format!("Choice([{}])", vals.join(", "))
        }
        ControlKind::ReadOnly => "ReadOnly".to_owned(),
        ControlKind::Meter => "Meter(0..1)".to_owned(),
        ControlKind::Action => "Action".to_owned(),
        ControlKind::Color => "Color(HSV)".to_owned(),
        ControlKind::KeyGrid {
            layers, rows, cols, ..
        } => {
            format!("KeyGrid({layers}x{rows}x{cols})")
        }
        ControlKind::Eq => "Eq".to_owned(),
        ControlKind::HallEffect { modes } => format!("HallEffect({modes} modes)"),
    }
}

fn cmd_status(json_out: bool) -> Result<()> {
    let mut perf = PerfSampler::new();
    std::thread::sleep(std::time::Duration::from_millis(40));
    let live = perf.sample();
    let pc = collect_pc_hardware_summary();
    let settings = Settings::load();
    let hid = hidapi::HidApi::new().context("initialize hidapi")?;
    let devices = scan_all_devices(&hid)?;

    let online = devices.iter().filter(|d| d.info().connected).count();
    let total = devices.len();

    if json_out {
        let dev_json: Vec<serde_json::Value> = devices
            .iter()
            .map(|d| {
                let i = d.info();
                json!({
                    "id": i.id,
                    "name": i.name,
                    "vendor": i.vendor,
                    "driver": i.driver,
                    "connected": i.connected,
                    "firmware": i.firmware,
                    "transport": i.transport,
                    "status": i.status_text,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "version": env!("CARGO_PKG_VERSION"),
                "active_profile": settings.active_profile,
                "theme": settings.theme_preset,
                "eco_mode": settings.low_footprint_mode,
                "system": {
                    "cpu": pc.cpu_name,
                    "threads": pc.cpu_cores_logical,
                    "board": pc.board_name,
                    "bios": pc.bios_version,
                    "gpu": pc.gpu_name,
                    "gpu_driver": pc.gpu_driver,
                    "cpu_usage_pct": live.cpu_usage_pct,
                    "ram_used_gb": live.ram_used_gb,
                    "ram_total_gb": live.ram_total_gb,
                },
                "online_devices": online,
                "total_devices": total,
                "devices": dev_json,
            }))?
        );
        return Ok(());
    }

    println!("=== OpenAIO System & Peripheral Status ===");
    println!(
        "  Platform: {} ({} threads) | {} (BIOS {})",
        pc.cpu_name, pc.cpu_cores_logical, pc.board_name, pc.bios_version
    );
    println!("  Graphics: {} (Driver {})", pc.gpu_name, pc.gpu_driver);
    println!(
        "  System:   CPU {:.1}% | RAM {:.1} / {:.0} GB ({:.0}%)",
        live.cpu_usage_pct, live.ram_used_gb, live.ram_total_gb, live.ram_usage_pct
    );
    println!(
        "  Settings: Profile '{}' | Theme '{}' | Eco={} | Tray={}",
        settings.active_profile,
        settings.theme_preset,
        settings.low_footprint_mode,
        settings.enable_tray_icon
    );
    println!("\n=== Devices ({online} Online / {total} Configured) ===");
    for d in &devices {
        let i = d.info();
        let st = if i.connected { "ONLINE " } else { "STANDBY" };
        println!("  [{st}] {:<36} ({}) — {}", i.name, i.driver, i.status_text);
    }
    Ok(())
}

fn cmd_list(json_out: bool) -> Result<()> {
    let hid = hidapi::HidApi::new().context("initialize hidapi")?;
    let devices = scan_all_devices(&hid)?;

    if json_out {
        let rows: Vec<serde_json::Value> = devices
            .iter()
            .map(|dev| {
                let info = dev.info();
                json!({
                    "id": info.id,
                    "name": info.name,
                    "vendor": info.vendor,
                    "driver": info.driver,
                    "connected": info.connected,
                    "vid": info.vid.map(|v| format!("{v:04X}")),
                    "pid": info.pid.map(|p| format!("{p:04X}")),
                    "firmware": info.firmware,
                    "transport": info.transport,
                    "status": info.status_text,
                    "controls": dev.controls(),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }

    println!("=== Raw HID Interfaces ===");
    let mut raw_rows: Vec<(u16, u16, u16, u16, i32, String, String)> = hid
        .device_list()
        .map(|d| {
            (
                d.vendor_id(),
                d.product_id(),
                d.usage_page(),
                d.usage(),
                d.interface_number(),
                d.manufacturer_string().unwrap_or("").trim().to_owned(),
                d.product_string().unwrap_or("").trim().to_owned(),
            )
        })
        .collect();
    raw_rows.sort();

    if raw_rows.is_empty() {
        println!("  (none)");
    } else {
        for (vid, pid, up, u, iface, mfg, prod) in raw_rows {
            let label = match (mfg.is_empty(), prod.is_empty()) {
                (true, true) => "(unnamed)".to_owned(),
                (false, true) => mfg,
                (true, false) => prod,
                (false, false) => format!("{mfg} - {prod}"),
            };
            println!(
                "  {vid:04X}:{pid:04X}  usage={up:04X}:{u:04X}  if={iface:2}  {label}"
            );
        }
    }

    println!("\n=== Recognized Devices ===");
    if devices.is_empty() {
        println!("  (none)");
    } else {
        for dev in &devices {
            let info = dev.info();
            let vid_pid = match (info.vid, info.pid) {
                (Some(v), Some(p)) => format!("{v:04X}:{p:04X}"),
                _ => "n/a".to_owned(),
            };
            let fw = info.firmware.as_deref().unwrap_or("n/a");
            let state_tag = if info.connected { "ONLINE" } else { "STANDBY" };
            let transport = if info.transport.is_empty() {
                "n/a"
            } else {
                info.transport.as_str()
            };
            println!(
                "\n[{}] [{}] {} ({})",
                state_tag, info.id, info.name, info.vendor
            );
            println!(
                "  category={:?}  driver={}  vid:pid={}  firmware={}  transport={}",
                info.category, info.driver, vid_pid, fw, transport
            );
            if !info.status_text.is_empty() {
                println!("  status={}", info.status_text);
            }
            for ctrl in dev.controls() {
                let rw = if ctrl.writable { "rw" } else { "ro" };
                println!(
                    "    - {:<20} [{}] {:<26} ({} / {})",
                    ctrl.id,
                    rw,
                    format_kind(&ctrl.kind),
                    ctrl.group,
                    ctrl.label
                );
            }
        }
    }

    Ok(())
}

fn cmd_get(dev_needle: &str, ctrl_id: &str) -> Result<()> {
    let hid = hidapi::HidApi::new().context("initialize hidapi")?;
    let mut devices = scan_all_devices(&hid)?;
    let dev = find_device(&mut devices, dev_needle)?;
    let info = dev.info();
    log::debug!("Querying '{}' on {}", ctrl_id, info.id);
    let val = dev.get(ctrl_id)?;
    println!("{}", serde_json::to_string(&val)?);
    Ok(())
}

fn cmd_set(dev_needle: &str, ctrl_id: &str, raw_json: &str) -> Result<()> {
    let value = parse_cli_value(raw_json)?;
    let hid = hidapi::HidApi::new().context("initialize hidapi")?;
    let mut devices = scan_all_devices(&hid)?;
    let dev = find_device(&mut devices, dev_needle)?;
    dev.set(ctrl_id, &value)?;
    println!("OK");
    Ok(())
}

fn cmd_latency(samples: usize, json_out: bool) -> Result<()> {
    let hid = hidapi::HidApi::new().context("initialize hidapi")?;
    let mut devices = scan_all_devices(&hid)?;
    let mut json_rows = Vec::new();
    if !json_out {
        println!(
            "{:<44} {:<18} {:>8} {:>8} {:>8} {:>8}",
            "Device", "Probe control", "min ms", "avg ms", "median", "max ms"
        );
    }
    for dev in &mut devices {
        let info = dev.info();
        if !info.connected {
            if !json_out {
                println!("{:<44} (standby)", info.name);
            }
            continue;
        }
        let controls = dev.controls();
        let probe = dev.poll_ids().into_iter().next().or_else(|| {
            controls
                .iter()
                .find(|c| {
                    !matches!(
                        c.kind,
                        ControlKind::Action
                            | ControlKind::Meter
                            | ControlKind::KeyGrid { .. }
                            | ControlKind::HallEffect { .. }
                            | ControlKind::Eq
                    )
                })
                .map(|c| c.id.clone())
        });
        let Some(probe) = probe else {
            if !json_out {
                println!("{:<44} (no readable control)", info.name);
            }
            continue;
        };
        let mut times = Vec::with_capacity(samples);
        let mut failed = 0usize;
        for _ in 0..samples {
            let t = std::time::Instant::now();
            if dev.get(&probe).is_err() {
                failed += 1;
            }
            times.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        times.sort_by(|a, b| a.total_cmp(b));
        let avg = times.iter().sum::<f64>() / times.len() as f64;
        if json_out {
            json_rows.push(json!({
                "id": info.id,
                "name": info.name,
                "probe_control": probe,
                "samples": samples,
                "failed": failed,
                "min_ms": times[0],
                "avg_ms": avg,
                "median_ms": times[times.len() / 2],
                "max_ms": times[times.len() - 1],
            }));
        } else {
            println!(
                "{:<44} {:<18} {:>8.2} {:>8.2} {:>8.2} {:>8.2}{}",
                info.name,
                probe,
                times[0],
                avg,
                times[times.len() / 2],
                times[times.len() - 1],
                if failed > 0 {
                    format!("  ({failed} failed)")
                } else {
                    String::new()
                }
            );
        }
    }
    if json_out {
        println!("{}", serde_json::to_string_pretty(&json_rows)?);
    }
    Ok(())
}

fn cmd_usb(json_out: bool) -> Result<()> {
    let snap = collect_usb_topology();
    if json_out {
        let hubs: Vec<serde_json::Value> = snap
            .hubs
            .iter()
            .map(|h| {
                let ports: Vec<serde_json::Value> = h
                    .ports
                    .iter()
                    .map(|p| {
                        json!({
                            "port": p.port_num,
                            "vid": format!("{:04X}", p.vid),
                            "pid": format!("{:04X}", p.pid),
                            "name": p.raw_name,
                            "service": p.service,
                            "interfaces": p.interfaces,
                            "wireless_dongle": p.is_wireless_dongle,
                            "audio_bridge": p.is_audio_bridge,
                        })
                    })
                    .collect();
                json!({
                    "hub_id": h.hub_id,
                    "controller": h.controller_label,
                    "ports": ports,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "root_hub_count": snap.root_hub_count,
                "hubs": hubs,
                "contention_tip": snap.contention_tip,
            }))?
        );
        return Ok(());
    }
    println!(
        "=== USB Hardware Topology ({} Root Hub(s), {} Active Hub Group(s)) ===",
        snap.root_hub_count,
        snap.hubs.len()
    );
    for hub in &snap.hubs {
        println!("\n[{}] ({})", hub.hub_id, hub.controller_label);
        for dev in &hub.ports {
            let mut flags = Vec::new();
            if dev.is_wireless_dongle {
                flags.push("2.4 GHz RF Dongle");
            }
            if dev.is_audio_bridge {
                flags.push("Audio Interface");
            }
            if !dev.interfaces.is_empty() {
                flags.push("Composite");
            }
            let flag_str = if flags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", flags.join(", "))
            };
            let if_str = if dev.interfaces.is_empty() {
                String::new()
            } else {
                format!(" ({})", dev.interfaces.join(", "))
            };
            println!(
                "  Port #{:02}  {:04X}:{:04X}  {}{}  svc={}{}",
                dev.port_num, dev.vid, dev.pid, dev.raw_name, if_str, dev.service, flag_str
            );
        }
    }
    if let Some(tip) = &snap.contention_tip {
        println!("\n[Port Tip] {tip}");
    }
    Ok(())
}

fn cmd_profile(args: &[String], json_out: bool) -> Result<()> {
    let Some(action) = args.first().map(String::as_str) else {
        bail!("'profile' requires list | apply <name> | save <name>");
    };
    let mut settings = Settings::load();
    match action {
        "list" => {
            let names = settings.profile_names();
            if json_out {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "active": settings.active_profile,
                        "profiles": names,
                    }))?
                );
            } else {
                println!("Active profile: {}", settings.active_profile);
                for n in names {
                    let marker = if n == settings.active_profile { "*" } else { " " };
                    println!("  {marker} {n}");
                }
            }
            Ok(())
        }
        "apply" => {
            let name = args
                .get(1)
                .ok_or_else(|| anyhow!("'profile apply' requires <name>"))?;
            let Some(loaded) = settings.activate_profile(name) else {
                bail!("profile '{name}' not found");
            };
            let hid = hidapi::HidApi::new().context("initialize hidapi")?;
            let mut devices = scan_all_devices(&hid)?;
            for dev in &mut devices {
                let info = dev.info();
                if let Some(saved_map) = loaded.get(&info.id) {
                    let ctrls = dev.controls();
                    let mut pairs: Vec<(&String, &Value)> = saved_map.iter().collect();
                    pairs.sort_by_key(|(id, _)| {
                        if *id == "output_endpoint"
                            || id.ends_with("_preset")
                            || *id == "dpi_stage_count"
                        {
                            0u8
                        } else {
                            1u8
                        }
                    });
                    for (cid, val) in pairs {
                        let ok_ctrl = ctrls.iter().find(|c| &c.id == cid).is_some_and(|c| {
                            c.writable
                                && !c.id.starts_with("os_")
                                && !c.id.starts_with("global_")
                                && !matches!(
                                    c.kind,
                                    ControlKind::Action | ControlKind::HallEffect { .. }
                                )
                        });
                        if ok_ctrl && let Err(e) = dev.set(cid, val) {
                            eprintln!("Warning: {} {cid}: {e}", info.name);
                        }
                    }
                }
            }
            settings.save()?;
            println!("Applied and saved active profile '{name}'");
            Ok(())
        }
        "save" => {
            let name = args
                .get(1)
                .ok_or_else(|| anyhow!("'profile save' requires <name>"))?;
            let hid = hidapi::HidApi::new().context("initialize hidapi")?;
            let mut devices = scan_all_devices(&hid)?;
            for dev in &mut devices {
                let info = dev.info();
                if !info.connected {
                    continue;
                }
                for ctrl in dev.controls() {
                    if !ctrl.writable
                        || ctrl.id.starts_with("os_")
                        || ctrl.id.starts_with("global_")
                        || matches!(
                            ctrl.kind,
                            ControlKind::Action
                                | ControlKind::Meter
                                | ControlKind::KeyGrid { .. }
                                | ControlKind::HallEffect { .. }
                        )
                    {
                        continue;
                    }
                    if let Ok(val) = dev.get(&ctrl.id) {
                        settings.set_control_value(&info.id, &ctrl.id, val);
                    }
                }
            }
            settings.save_current_to_profile(name);
            settings.save()?;
            println!("Saved connected device settings to profile '{name}'");
            Ok(())
        }
        other => bail!("unknown 'profile' subcommand '{other}'"),
    }
}

fn cmd_plugins() -> Result<()> {
    println!("=== Plugin Search Directories ===");
    for dir in plugin_search_dirs() {
        println!("  {}", dir.display());
    }

    let loader = PluginDriver::new();
    println!("\n=== Loaded Plugins ===");
    let summaries = loader.summaries();
    if summaries.is_empty() {
        println!("  (no plugins loaded)");
    } else {
        for s in summaries {
            println!(
                "  {} (ABI v{}, {} device(s)) - {}",
                s.name,
                s.abi_version,
                s.device_count,
                s.path.display()
            );
        }
    }

    if !loader.warnings.is_empty() {
        println!("\n=== Plugin Load Warnings ===");
        for w in &loader.warnings {
            println!("  ! {w}");
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();

    let raw_args: Vec<String> = env::args().skip(1).collect();
    let json_out = raw_args.iter().any(|a| a == "--json");
    let args: Vec<String> = raw_args.into_iter().filter(|a| a != "--json").collect();
    let Some(sub) = args.first().map(String::as_str) else {
        print_usage();
        bail!("missing subcommand");
    };

    match sub {
        "status" => cmd_status(json_out),
        "list" => cmd_list(json_out),
        "usb" => cmd_usb(json_out),
        "profile" => cmd_profile(&args[1..], json_out),
        "get" => {
            if args.len() != 3 {
                print_usage();
                bail!("'get' requires <device-id-substring> <control-id>");
            }
            cmd_get(&args[1], &args[2])
        }
        "set" => {
            if args.len() != 4 {
                print_usage();
                bail!("'set' requires <device-id-substring> <control-id> <json-value>");
            }
            cmd_set(&args[1], &args[2], &args[3])
        }
        "plugins" => cmd_plugins(),
        "latency" => {
            let n = args
                .get(1)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(20)
                .clamp(1, 500);
            cmd_latency(n, json_out)
        }
        "-h" | "--help" | "help" => {
            print_usage();
            Ok(())
        }
        other => {
            print_usage();
            bail!("unknown subcommand '{other}'")
        }
    }
}
