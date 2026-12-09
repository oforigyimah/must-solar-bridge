use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use must_solar_bridge::{
    reader::{Config, Mode, ReadError, Reader},
    service, telemetry,
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[derive(Parser)]
#[command(
    version,
    about = "MUST Solar Bridge: read-only inverter telemetry for Linux"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Ports,
    Identify(Connection),
    Read(Connection),
    Serve(Serve),
}

fn seconds(value: &str) -> std::result::Result<f64, String> {
    let value = value
        .parse::<f64>()
        .map_err(|_| "Expected a number of seconds".to_string())?;
    if !value.is_finite() || value < 0.001 || value > 3600.0 {
        return Err("Must be between 0.001 and 3600 seconds".into());
    }
    Ok(value)
}

#[derive(Args)]
struct Connection {
    #[arg(long, help = "USB serial path, preferably /dev/serial/by-id/...")]
    port: String,
    #[arg(long,default_value_t=19200,value_parser=clap::value_parser!(u32).range(1..))]
    baud: u32,
    #[arg(long,default_value_t=4,value_parser=clap::value_parser!(u8).range(1..=247))]
    slave: u8,
    #[arg(long,default_value="2",value_parser=seconds)]
    timeout: f64,
    #[arg(long, value_enum, default_value = "auto")]
    mode: Mode,
    #[arg(long,default_value="20",value_parser=seconds)]
    listen_timeout: f64,
}

impl Connection {
    fn config(&self) -> Config {
        Config {
            port: self.port.clone(),
            baud: self.baud,
            slave: self.slave,
            timeout: Duration::from_secs_f64(self.timeout),
            listen_timeout: Duration::from_secs_f64(self.listen_timeout),
            probe_time: Duration::from_secs(5),
            gap: Duration::from_millis(200),
            mode: self.mode,
        }
    }
}

#[derive(Args)]
struct Serve {
    #[command(flatten)]
    connection: Connection,
    #[arg(long,default_value="5",value_parser=seconds)]
    interval: f64,
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    #[arg(long, default_value_t = 8080)]
    http_port: u16,
}

fn ports() -> Result<Value> {
    let ports = serialport::available_ports()?
        .into_iter()
        .map(|port| {
            let (description, hardware_id) = match port.port_type {
                serialport::SerialPortType::UsbPort(info) => (
                    info.product.unwrap_or_else(|| "USB serial adapter".into()),
                    format!(
                        "USB VID:PID={:04X}:{:04X}{}",
                        info.vid,
                        info.pid,
                        info.serial_number
                            .map(|s| format!(" SER={s}"))
                            .unwrap_or_default()
                    ),
                ),
                _ => ("n/a".into(), "n/a".into()),
            };
            json!({"port":port.port_name,"description":description,"hardware_id":hardware_id})
        })
        .collect::<Vec<_>>();
    Ok(json!(ports))
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let read = matches!(&cli.command, Command::Read(_));
    let stop = Arc::new(AtomicBool::new(false));
    let handler_stop = stop.clone();
    ctrlc::set_handler(move || handler_stop.store(true, Ordering::Relaxed))
        .context("Install signal handler")?;
    let result: Result<()> = match cli.command {
        Command::Ports => {
            println!("{}", serde_json::to_string_pretty(&ports()?)?);
            Ok(())
        }
        Command::Identify(connection) | Command::Read(connection) => {
            let mut reader = Reader::new(connection.config(), stop)?;
            let identity = telemetry::identify(&mut reader)?;
            let output = if read {
                telemetry::check_identity(&identity)?;
                serde_json::to_value(telemetry::poll(&mut reader, &identity)?)?
            } else {
                serde_json::to_value(identity)?
            };
            println!("{}", serde_json::to_string_pretty(&output)?);
            Ok(())
        }
        Command::Serve(args) => service::serve(
            args.connection.config(),
            &args.host,
            args.http_port,
            Duration::from_secs_f64(args.interval),
            stop,
        ),
    };
    result
}

fn main() {
    if let Err(error) = run() {
        if matches!(
            error.downcast_ref::<ReadError>(),
            Some(ReadError::Cancelled)
        ) {
            return;
        }
        eprintln!("ERROR {error:#}");
        std::process::exit(1);
    }
}
