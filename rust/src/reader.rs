use crate::protocol::{ExchangeDecoder, Observation, crc16, frame};
use clap::ValueEnum;
use serialport::{DataBits, FlowControl, Parity, SerialPort, StopBits};
use std::{
    collections::BTreeMap,
    fmt,
    io::{self, Read, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Mode {
    Auto,
    Listen,
    Poll,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Listen => "listen",
            Self::Poll => "poll",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub port: String,
    pub baud: u32,
    pub slave: u8,
    pub timeout: Duration,
    pub listen_timeout: Duration,
    pub probe_time: Duration,
    pub gap: Duration,
    pub mode: Mode,
}

#[derive(Debug)]
pub enum ReadError {
    Cancelled,
    Other(String),
}
impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("Reading cancelled"),
            Self::Other(s) => f.write_str(s),
        }
    }
}
impl std::error::Error for ReadError {}
impl From<io::Error> for ReadError {
    fn from(e: io::Error) -> Self {
        Self::Other(e.to_string())
    }
}
impl From<serialport::Error> for ReadError {
    fn from(e: serialport::Error) -> Self {
        Self::Other(e.to_string())
    }
}
pub type Result<T> = std::result::Result<T, ReadError>;

pub struct Reading {
    pub values: Vec<u16>,
    pub observed: Observation,
}
pub trait Registers {
    fn read_registers(&mut self, address: u16, count: u16) -> Result<Reading>;
    fn mode(&self) -> Mode;
}

pub fn wait(stop: &AtomicBool, duration: Duration) -> Result<()> {
    let end = Instant::now() + duration;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(ReadError::Cancelled);
        }
        let remaining = end.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

pub struct Reader {
    config: Config,
    stop: Arc<AtomicBool>,
    port: Option<Box<dyn SerialPort>>,
    effective_mode: Option<Mode>,
    decoder: ExchangeDecoder,
    delivered: BTreeMap<(u16, u16), u64>,
    last_transaction: Option<Instant>,
}

impl Reader {
    pub fn new(config: Config, stop: Arc<AtomicBool>) -> Result<Self> {
        if config.baud == 0
            || !(1..=247).contains(&config.slave)
            || config.timeout.is_zero()
            || config.listen_timeout.is_zero()
        {
            return Err(ReadError::Other(
                "Invalid baud, slave address or timeout".into(),
            ));
        }
        let decoder = ExchangeDecoder::new(config.slave, config.timeout);
        Ok(Self {
            config,
            stop,
            port: None,
            effective_mode: None,
            decoder,
            delivered: BTreeMap::new(),
            last_transaction: None,
        })
    }

    fn check_cancelled(&self) -> Result<()> {
        if self.stop.load(Ordering::Relaxed) {
            Err(ReadError::Cancelled)
        } else {
            Ok(())
        }
    }

    fn open(&mut self) -> Result<()> {
        self.check_cancelled()?;
        if self.port.is_none() {
            let mut port = serialport::new(&self.config.port, self.config.baud)
                .data_bits(DataBits::Eight)
                .parity(Parity::None)
                .stop_bits(StopBits::One)
                .flow_control(FlowControl::None)
                .timeout(Duration::from_millis(100))
                .dtr_on_open(false)
                .exclusive(true)
                .open()
                .map_err(|error| {
                    ReadError::Other(format!("Could not open {}: {error}", self.config.port))
                })?;
            // A PTY has no modem-control lines. Native adapters support this;
            // subsequent serial I/O still reports any actual transport failure.
            let _ = port.write_request_to_send(false);
            self.port = Some(port);
        }
        Ok(())
    }

    pub fn reset(&mut self) {
        self.port = None;
        self.effective_mode = None;
        self.decoder = ExchangeDecoder::new(self.config.slave, self.config.timeout);
        self.delivered.clear();
    }

    fn receive_bytes(&mut self, deadline: Instant, maximum_wait: Duration) -> Result<Vec<u8>> {
        self.check_cancelled()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(Vec::new());
        }
        self.open()?;
        let port = self.port.as_mut().expect("port opened");
        port.set_timeout(remaining.min(maximum_wait).min(Duration::from_millis(100)))?;
        let mut data = [0u8; 256];
        match port.read(&mut data) {
            Ok(0) => Err(ReadError::Other("Serial connection closed".into())),
            Ok(n) => Ok(data[..n].to_vec()),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                ) =>
            {
                self.check_cancelled()?;
                Ok(Vec::new())
            }
            Err(e) => Err(e.into()),
        }
    }

    fn receive(&mut self, deadline: Instant) -> Result<()> {
        let data = self.receive_bytes(deadline, Duration::from_millis(100))?;
        self.decoder.feed(&data, Observation::now());
        Ok(())
    }

    fn select_mode(&mut self) -> Result<Mode> {
        self.open()?;
        if let Some(mode) = self.effective_mode {
            return Ok(mode);
        }
        let mode = match self.config.mode {
            Mode::Auto => {
                let deadline = Instant::now() + self.config.probe_time;
                while Instant::now() < deadline && self.decoder.read_requests == 0 {
                    self.receive(deadline)?;
                }
                self.check_cancelled()?;
                if self.decoder.read_requests > 0 {
                    eprintln!(
                        "INFO Existing Modbus requests detected; using listen mode without transmitting"
                    );
                    Mode::Listen
                } else {
                    eprintln!("INFO No existing Modbus requests detected; using poll mode");
                    Mode::Poll
                }
            }
            mode => mode,
        };
        self.effective_mode = Some(mode);
        Ok(mode)
    }

    fn listen(&mut self, address: u16, count: u16) -> Result<Reading> {
        let deadline = Instant::now() + self.config.listen_timeout;
        loop {
            self.check_cancelled()?;
            let previous = *self.delivered.get(&(address, count)).unwrap_or(&0);
            let block = self
                .decoder
                .blocks
                .values()
                .filter(|block| {
                    block.address <= address
                        && u32::from(address) + u32::from(count)
                            <= u32::from(block.address) + block.values.len() as u32
                        && block.sequence > previous
                        && block.observed.instant.elapsed() <= self.config.listen_timeout
                })
                .max_by_key(|block| block.sequence);
            if let Some(block) = block {
                let start = usize::from(address - block.address);
                let reading = Reading {
                    values: block.values[start..start + usize::from(count)].to_vec(),
                    observed: block.observed,
                };
                self.delivered.insert((address, count), block.sequence);
                return Ok(reading);
            }
            if Instant::now() >= deadline {
                break;
            }
            self.receive(deadline)?;
        }
        Err(ReadError::Other(format!(
            "No fresh observed request/reply for registers {address}..{} within {}s (listen mode sends no requests)",
            u32::from(address) + u32::from(count) - 1,
            self.config.listen_timeout.as_secs_f64()
        )))
    }

    fn poll(&mut self, address: u16, count: u16) -> Result<Reading> {
        if let Some(last) = self.last_transaction {
            let gap = self.config.gap.max(Duration::from_secs_f64(
                3.5 * 11.0 / f64::from(self.config.baud),
            ));
            wait(&self.stop, gap.saturating_sub(last.elapsed()))?;
        }
        let result = self.poll_transaction(address, count);
        self.last_transaction = Some(Instant::now());
        result
    }

    fn poll_transaction(&mut self, address: u16, count: u16) -> Result<Reading> {
        let quiet_deadline = Instant::now() + self.config.timeout;
        loop {
            if Instant::now() >= quiet_deadline {
                return Err(ReadError::Other(
                    "USB stream did not become quiet before request".into(),
                ));
            }
            if self
                .receive_bytes(quiet_deadline, Duration::from_millis(50))?
                .is_empty()
            {
                break;
            }
        }
        self.check_cancelled()?;
        let mut payload = vec![self.config.slave, 3];
        payload.extend(address.to_be_bytes());
        payload.extend(count.to_be_bytes());
        // This is the only serial transmit path: function 03, never settings writes.
        self.port
            .as_mut()
            .expect("port opened")
            .write_all(&frame(&payload))?;
        let deadline = Instant::now() + self.config.timeout;
        let size = usize::from(count) * 2 + 5;
        let mut data = Vec::new();
        let mut problem = String::new();
        let mut checked_header = false;
        while Instant::now() < deadline {
            data.extend(self.receive_bytes(deadline, Duration::from_millis(100))?);
            if !checked_header && data.len() >= 3 {
                checked_header = true;
                if data[0] != self.config.slave {
                    problem = format!("Unexpected slave address {}", data[0]);
                } else if ![3, 0x83].contains(&data[1]) {
                    problem = format!("Unexpected function {:02x}", data[1]);
                } else if data[1] == 3 && usize::from(data[2]) != usize::from(count) * 2 {
                    problem = format!("Unexpected byte count {} (expected {})", data[2], count * 2);
                }
            }
            for start in 0..data.len().saturating_sub(4) {
                if data[start] != self.config.slave || ![3, 0x83].contains(&data[start + 1]) {
                    continue;
                }
                let exception = data[start + 1] == 0x83;
                if !exception && usize::from(data[start + 2]) != usize::from(count) * 2 {
                    continue;
                }
                let length = if exception { 5 } else { size };
                if data.len() - start < length {
                    continue;
                }
                let candidate = &data[start..start + length];
                if crc16(candidate) != 0 {
                    problem = "Response CRC mismatch".into();
                    continue;
                }
                if exception {
                    return Err(ReadError::Other(format!(
                        "Modbus exception 0x{:02x} at register {address}",
                        candidate[2]
                    )));
                }
                return Ok(Reading {
                    values: candidate[3..length - 2]
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|bytes| u16::from_be_bytes(*bytes))
                        .collect(),
                    observed: Observation::now(),
                });
            }
            if data.len() > 512 {
                data.drain(..data.len() - 260);
            }
        }
        Err(ReadError::Other(format!(
            "Response timeout without a valid frame{}",
            if problem.is_empty() {
                String::new()
            } else {
                format!(": {problem}")
            }
        )))
    }
}

impl Registers for Reader {
    fn read_registers(&mut self, address: u16, count: u16) -> Result<Reading> {
        if !(1..=125).contains(&count) || u32::from(address) + u32::from(count) > 65536 {
            return Err(ReadError::Other("Invalid register address or count".into()));
        }
        let result = match self.select_mode()? {
            Mode::Listen => self.listen(address, count),
            Mode::Poll => self.poll(address, count),
            Mode::Auto => unreachable!("auto mode resolved"),
        };
        if result.is_err() {
            self.reset();
        }
        result
    }
    fn mode(&self) -> Mode {
        self.effective_mode.unwrap_or(self.config.mode)
    }
}
