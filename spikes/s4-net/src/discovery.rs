//! mDNS advertise + browse for `_yoink._udp.local` using mdns-sd.
//!
//! `ServiceInfo::enable_addr_auto()` is deliberately used instead of
//! enumerating addresses ourselves — it makes the daemon advertise on every
//! interface it knows about, which is exactly the thing spike question 3 asks
//! about (VPN + virtual adapters present).

use anyhow::{Context, Result};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

use crate::cert::Fingerprint;
use crate::proto::{RoomHint, SERVICE_TYPE, hostname, sanitize_hint};

/// Register `_yoink._udp.local` with the full TXT schema from spec 3.6 and
/// print what was registered. Blocks until `ctrl_c`, then unregisters so the
/// browser sees a `ServiceRemoved` event.
///
/// `fuzz_txt` injects a hostile extra TXT key (long value + control/bidi
/// characters) to exercise the display path — spike question 4.
pub async fn advertise(
    port: u16,
    room_name: &str,
    instance: Option<String>,
    host_fp: Option<Fingerprint>,
    fuzz_txt: bool,
) -> Result<()> {
    let mdns = ServiceDaemon::new().context("ServiceDaemon::new failed")?;
    let host = sanitize_hint(&hostname(), 63);
    let host_fqdn = format!("{host}.local.");
    let instance = instance.unwrap_or_else(|| format!("yoink-{host}"));
    let fp_prefix = host_fp
        .map(|f| f.prefix_hex())
        .unwrap_or_else(|| "00000000".into());

    let mut props: Vec<(String, String)> = vec![
        ("v".into(), crate::proto::PROTOCOL_VERSION.to_string()),
        ("rid".into(), "s4-room-0001".into()),
        ("rn".into(), sanitize_hint(room_name, 63)),
        ("hn".into(), host.clone()),
        ("mc".into(), "1".into()),
        ("fp".into(), fp_prefix),
    ];
    if fuzz_txt {
        // A value near the 255-byte single-string TXT limit plus control and
        // bidi-override characters. mdns TXT values are byte strings, so this
        // is legal on the wire but hostile on screen.
        let mut bad = "A".repeat(200);
        bad.push('\u{1b}');
        bad.push('\u{202e}');
        bad.push_str("txt-reversed");
        props.push(("bad".into(), bad));
    }

    let info = ServiceInfo::new(SERVICE_TYPE, &instance, &host_fqdn, "", port, &props[..])
        .context("ServiceInfo::new failed")?
        .enable_addr_auto();
    let fullname = info.get_fullname().to_string();

    mdns.register(info).context("mdns register failed")?;

    println!("[advertise] registered:");
    println!("  type     = {SERVICE_TYPE}");
    println!("  instance = {}", sanitize_hint(&instance, 64));
    println!("  fullname = {}", sanitize_hint(&fullname, 128));
    println!("  host     = {}", sanitize_hint(&host_fqdn, 64));
    println!("  port     = {port}");
    println!("  addrs    = auto (all interfaces the daemon sees)");
    for (k, v) in &props {
        println!("  txt {k:3} = {}", sanitize_hint(v, 80));
    }
    println!("[advertise] serving until ctrl-c");

    tokio::signal::ctrl_c().await?;
    println!("[advertise] unregistering {fullname}");
    if let Err(e) = mdns.unregister(&fullname) {
        eprintln!("[advertise] unregister failed: {e}");
    }
    let _ = mdns.shutdown();
    Ok(())
}

/// Browse for `seconds`, printing every found/resolved/removed instance with
/// parsed TXT fields and a relative timestamp.
pub fn browse(seconds: u64) -> Result<()> {
    let mdns = ServiceDaemon::new().context("ServiceDaemon::new failed")?;
    let rx = mdns
        .browse(SERVICE_TYPE)
        .context("mdns browse failed (bad service type?)")?;
    println!("[browse] searching {SERVICE_TYPE} for {seconds}s");

    let start = std::time::Instant::now();
    let deadline = start + std::time::Duration::from_secs(seconds);
    loop {
        let now = std::time::Instant::now();
        if now >= deadline {
            break;
        }
        match rx.recv_timeout(deadline - now) {
            Ok(event) => {
                let t = now.duration_since(start);
                print_event(&event, t);
            }
            // Timeout is the normal end of a bounded browse; Disconnected
            // means the daemon died. Either way we stop.
            Err(e) => {
                println!("[browse] channel ended: {e}");
                break;
            }
        }
    }
    let _ = mdns.shutdown();
    Ok(())
}

/// Print one browse event with timestamp; TXT values are sanitised before
/// printing (spec 3.6 — they are untrusted hints).
fn print_event(event: &ServiceEvent, t: std::time::Duration) {
    let t = format!("{:>6.1}s", t.as_secs_f64());
    match event {
        ServiceEvent::ServiceFound(_ty, fullname) => {
            println!("[{t}] found    {}", sanitize_hint(&fullname, 128));
        }
        ServiceEvent::ServiceResolved(info) => {
            println!("[{t}] resolved {}", sanitize_hint(&info.fullname, 128));
            let mut addrs: Vec<String> = info.addresses.iter().map(|a| format!("{a:?}")).collect();
            addrs.sort();
            println!(
                "         addrs = [{}] port = {}",
                addrs.join(", "),
                info.port
            );
            let hint = RoomHint::from_txt(&info.txt_properties);
            println!(
                "         v={:?} rid={:?} rn={:?} hn={:?} mc={:?} fp={:?}",
                hint.version,
                hint.room_id,
                hint.room_name,
                hint.host_name,
                hint.member_count,
                hint.fingerprint_prefix
            );
            // Print every property the peer sent, sanitised — including
            // unknown/hostile keys.
            for p in info.txt_properties.iter() {
                println!(
                    "         txt {} = {:?}",
                    sanitize_hint(p.key(), 32),
                    sanitize_hint(p.val_str(), 80)
                );
            }
        }
        ServiceEvent::ServiceRemoved(_ty, fullname) => {
            println!("[{t}] removed  {}", sanitize_hint(&fullname, 128));
        }
        other => println!("[{t}] {other:?}"),
    }
}
