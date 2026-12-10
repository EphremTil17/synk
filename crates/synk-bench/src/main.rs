//! `synk-bench`: the host-side cost of Synk's input path.
//!
//! The sweep drives the production phone sender (`UdpInputSender`) into the production host path
//! (`UdpInputReceiver`, `UdpOpener`, `HostInputProcessor`, `SendInput`) over loopback and reports
//! latency percentiles, loss and the sender's own pacing error per rate. `--listen` and `--target`
//! split sender and receiver across two machines to measure loss and arrival jitter on a real network.

#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "synk-bench is a command-line tool: its report and its errors go to the terminal"
)]

mod pace;
mod receiver;
mod remote;
mod report;
mod stats;
mod sweep;

use std::fmt::Write;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::time::Duration;

use synk_core::host_input::{InputSink, SendInputSink};

pub const KEY_LEN: usize = 32;

const RATES_HZ: [u32; 5] = [60, 120, 240, 500, 1000];
/// Bounds on `--target`, which keeps two 8-byte log entries per packet: at most 6 million packets.
const MAX_RATE_HZ: u32 = 10_000;
const MAX_SECONDS: u32 = 600;
const USAGE: &str = "usage:
  synk-bench [--quick] [--no-inject]
  synk-bench --listen <addr:port>
  synk-bench --target <addr:port> --key <64 hex chars> --rate <hz> [--seconds <n>]";

#[derive(Debug, PartialEq)]
enum Mode {
    Sweep {
        quick: bool,
        inject: bool,
    },
    Listen(SocketAddr),
    Target {
        addr: SocketAddr,
        key: [u8; KEY_LEN],
        hz: u32,
        seconds: u32,
    },
}

fn main() -> ExitCode {
    let mode = match parse(std::env::args().skip(1)) {
        Ok(mode) => mode,
        Err(msg) => {
            eprintln!("{msg}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let result = match mode {
        Mode::Sweep { quick, inject } => run_sweep(quick, inject),
        Mode::Listen(addr) => remote::listen(addr),
        Mode::Target {
            addr,
            key,
            hz,
            seconds,
        } => remote::send(addr, &key, hz, seconds),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("synk-bench: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run_sweep(quick: bool, inject: bool) -> Result<(), String> {
    let (warmup, measure) = if quick {
        (Duration::from_millis(300), Duration::from_secs(1))
    } else {
        (Duration::from_secs(1), Duration::from_secs(5))
    };
    let mut steps = Vec::with_capacity(RATES_HZ.len());
    for hz in RATES_HZ {
        let sink: Box<dyn InputSink> = if inject {
            Box::new(SendInputSink)
        } else {
            Box::new(receiver::CountingSink)
        };
        steps
            .push(sweep::run_step(hz, warmup, measure, sink).map_err(|e| format!("{hz} Hz: {e}"))?);
    }
    report::print_sweep(&steps, inject);
    Ok(())
}

fn parse(args: impl Iterator<Item = String>) -> Result<Mode, String> {
    let (mut quick, mut no_inject) = (false, false);
    let (mut listen, mut target, mut key, mut rate, mut seconds) = (None, None, None, None, None);
    let mut args = args;
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "--quick" => quick = true,
            "--no-inject" => no_inject = true,
            "--listen" => listen = Some(value("--listen")?),
            "--target" => target = Some(value("--target")?),
            "--key" => key = Some(value("--key")?),
            "--rate" => rate = Some(value("--rate")?),
            "--seconds" => seconds = Some(value("--seconds")?),
            other => return Err(format!("unknown argument {other}")),
        }
    }

    let addr = |s: &str| {
        s.parse::<SocketAddr>()
            .map_err(|e| format!("bad address {s}: {e}"))
    };
    let number = |name: &str, s: &str, max: u32| {
        s.parse::<u32>()
            .ok()
            .filter(|n| (1..=max).contains(n))
            .ok_or_else(|| format!("{name} must be an integer from 1 to {max}"))
    };
    match (listen, target) {
        (Some(_), Some(_)) => Err("--listen and --target are exclusive".into()),
        (Some(listen), None) => {
            if quick || no_inject || key.is_some() || rate.is_some() || seconds.is_some() {
                return Err("--listen takes no other options".into());
            }
            Ok(Mode::Listen(addr(&listen)?))
        }
        (None, Some(target)) => {
            if quick || no_inject {
                return Err("--target takes no sweep options".into());
            }
            let key = key.ok_or("--target needs --key")?;
            let rate = rate.ok_or("--target needs --rate")?;
            Ok(Mode::Target {
                addr: addr(&target)?,
                key: from_hex(&key).ok_or("--key must be 64 hex characters")?,
                hz: number("--rate", &rate, MAX_RATE_HZ)?,
                seconds: seconds.map_or(Ok(10), |s| number("--seconds", &s, MAX_SECONDS))?,
            })
        }
        (None, None) => {
            if key.is_some() || rate.is_some() || seconds.is_some() {
                return Err("--key, --rate and --seconds go with --target".into());
            }
            Ok(Mode::Sweep {
                quick,
                inject: !no_inject,
            })
        }
    }
}

pub fn to_hex(bytes: &[u8; KEY_LEN]) -> String {
    bytes.iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

fn from_hex(s: &str) -> Option<[u8; KEY_LEN]> {
    if s.len() != KEY_LEN * 2 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; KEY_LEN];
    for (byte, pair) in out.iter_mut().zip(s.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &[&str]) -> Result<Mode, String> {
        parse(args.iter().map(ToString::to_string))
    }

    #[test]
    fn hex_round_trips_and_rejects_bad_input() {
        let key: [u8; KEY_LEN] = std::array::from_fn(|i| u8::try_from(i * 7).unwrap());
        assert_eq!(from_hex(&to_hex(&key)), Some(key));
        assert_eq!(from_hex("zz"), None);
        assert_eq!(from_hex(&"g".repeat(64)), None);
        assert_eq!(from_hex(&"é".repeat(32)), None);
    }

    #[test]
    fn modes_parse() {
        assert_eq!(
            parsed(&[]),
            Ok(Mode::Sweep {
                quick: false,
                inject: true
            })
        );
        assert_eq!(
            parsed(&["--quick", "--no-inject"]),
            Ok(Mode::Sweep {
                quick: true,
                inject: false
            })
        );
        assert_eq!(
            parsed(&["--listen", "127.0.0.1:5000"]),
            Ok(Mode::Listen("127.0.0.1:5000".parse().unwrap()))
        );
        let key = "ab".repeat(32);
        assert!(matches!(
            parsed(&["--target", "127.0.0.1:5000", "--key", &key, "--rate", "500"]),
            Ok(Mode::Target {
                hz: 500,
                seconds: 10,
                ..
            })
        ));
        assert!(parsed(&["--target", "127.0.0.1:5000", "--rate", "500"]).is_err());
        assert!(parsed(&["--listen", "127.0.0.1:5000", "--quick"]).is_err());
        assert!(parsed(&["--rate", "500"]).is_err());
        let zero_rate = ["--target", "127.0.0.1:5000", "--key", &key, "--rate", "0"];
        assert_eq!(
            parsed(&zero_rate),
            Err("--rate must be an integer from 1 to 10000".to_string())
        );
        let too_fast = [
            "--target",
            "127.0.0.1:5000",
            "--key",
            &key,
            "--rate",
            "10001",
        ];
        assert!(parsed(&too_fast).is_err());
        let too_long = [
            "--target",
            "127.0.0.1:5000",
            "--key",
            &key,
            "--rate",
            "10",
            "--seconds",
            "601",
        ];
        assert!(parsed(&too_long).is_err());
        assert!(parsed(&["--bogus"]).is_err());
    }
}
