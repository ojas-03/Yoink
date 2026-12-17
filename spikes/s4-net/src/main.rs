//! `s4-net` — spike S4 binary. See README.md for the run matrix.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use s4_net::cert::{Fingerprint, Identity};
use s4_net::{Alpn, cert, discovery, node};

#[derive(Parser)]
#[command(
    name = "s4-net",
    about = "Spike S4: quinn transport + mdns-sd discovery prototype"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Advertise _yoink._udp.local with the spec's TXT schema.
    Advertise {
        /// UDP port the (hypothetical) QUIC endpoint would listen on.
        #[arg(long, default_value_t = 7430)]
        port: u16,
        /// Room name placed in the `rn` TXT key.
        #[arg(long, default_value = "s4 test room")]
        room_name: String,
        /// mDNS instance name; defaults to yoink-<hostname>.
        #[arg(long)]
        instance: Option<String>,
        /// Identity dir to derive the `fp` prefix from (created if absent).
        #[arg(long)]
        identity: Option<PathBuf>,
        /// Inject a hostile extra TXT key (long value + control/bidi chars).
        #[arg(long)]
        fuzz_txt: bool,
    },
    /// Browse for _yoink._udp.local and print every event.
    Browse {
        /// How long to browse.
        #[arg(long, default_value_t = 15)]
        seconds: u64,
    },
    /// QUIC endpoint accepting connections.
    Serve {
        /// UDP port to bind.
        #[arg(long, default_value_t = 7430)]
        port: u16,
        /// Which ALPN protocol this endpoint speaks.
        #[arg(long, value_enum)]
        alpn: Alpn,
        /// Client cert fingerprints to accept on yoink/1 (repeatable or
        /// comma-separated; also read from env S4_PINNED).
        #[arg(long, env = "S4_PINNED", value_delimiter = ',')]
        pinned: Vec<String>,
        /// Directory holding cert.der/key.der; generated if absent.
        #[arg(long)]
        identity: Option<PathBuf>,
    },
    /// Dial a server, exchange Hello, run the datagram ping loop.
    Connect {
        /// Server address, host:port or ip:port.
        addr: SocketAddr,
        /// ALPN to offer (must match the server or the handshake fails).
        #[arg(long, value_enum, default_value = "pair")]
        alpn: Alpn,
        /// Expected server cert fingerprint (sha256 hex) for yoink/1.
        #[arg(long)]
        fp: Option<String>,
        /// Number of datagrams to send.
        #[arg(long, default_value_t = 1000)]
        count: u64,
        /// Milliseconds to wait for echoes after the last send.
        #[arg(long, default_value_t = 5000)]
        wait_ms: u64,
        /// Directory holding cert.der/key.der; generated if absent.
        #[arg(long)]
        identity: Option<PathBuf>,
    },
    /// Sustained Ping-frame rate on a stream against a `serve` peer.
    Bench {
        /// Server address, host:port or ip:port.
        #[arg(long)]
        addr: SocketAddr,
        /// Target messages per second.
        #[arg(long, default_value_t = 1000)]
        rate: u64,
        /// Duration of the run.
        #[arg(long, default_value_t = 10)]
        seconds: u64,
        /// Directory holding cert.der/key.der; generated if absent.
        #[arg(long)]
        identity: Option<PathBuf>,
    },
    /// Print the local certificate's SHA-256 fingerprint.
    Fingerprint {
        /// Directory holding cert.der/key.der; generated if absent.
        #[arg(long)]
        identity: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Command::Advertise {
            port,
            room_name,
            instance,
            identity,
            fuzz_txt,
        } => {
            let fp = match &identity {
                Some(dir) => Some(cert::load_or_generate(dir)?.fingerprint()),
                None => None,
            };
            discovery::advertise(port, &room_name, instance, fp, fuzz_txt).await
        }
        Command::Browse { seconds } => discovery::browse(seconds),
        Command::Serve {
            port,
            alpn,
            pinned,
            identity,
        } => {
            let id = load_identity(identity)?;
            let pinned = parse_pins(&pinned)?;
            node::serve(port, alpn, pinned, &id).await
        }
        Command::Connect {
            addr,
            alpn,
            fp,
            count,
            wait_ms,
            identity,
        } => {
            let id = load_identity(identity)?;
            let pin = fp.as_deref().map(Fingerprint::from_hex).transpose()?;
            node::connect(addr, alpn, pin, count, Duration::from_millis(wait_ms), &id).await
        }
        Command::Bench {
            addr,
            rate,
            seconds,
            identity,
        } => {
            let id = load_identity(identity)?;
            node::bench(addr, rate, seconds, &id).await
        }
        Command::Fingerprint { identity } => {
            let id = load_identity(identity)?;
            println!("{}", id.fingerprint().to_hex());
            Ok(())
        }
    }
}

fn load_identity(dir: Option<PathBuf>) -> Result<Identity> {
    match dir {
        Some(d) => cert::load_or_generate(&d).with_context(|| format!("identity dir {d:?}")),
        None => cert::generate(),
    }
}

fn parse_pins(hexes: &[String]) -> Result<HashSet<[u8; 32]>> {
    hexes
        .iter()
        .map(|h| Fingerprint::from_hex(h).map(|f| f.0))
        .collect()
}
