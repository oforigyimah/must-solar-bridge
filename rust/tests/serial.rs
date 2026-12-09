use must_solar_bridge::{
    protocol::frame,
    reader::{Config, Mode, Reader, Registers},
    telemetry,
};
use serialport::{SerialPort, TTYPort};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

// Forking CLI tests can briefly inherit another test's advisory port lock
// before exec closes it. Keep this Linux serial/CLI suite in one test lane.
static SERIAL_TEST: Mutex<()> = Mutex::new(());
fn serial_test() -> std::sync::MutexGuard<'static, ()> {
    SERIAL_TEST
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

fn data() -> BTreeMap<u16, u16> {
    let mut data: BTreeMap<u16, u16> = telemetry::BLOCKS
        .into_iter()
        .flat_map(|(a, n)| (a..a + n).map(|a| (a, 0)))
        .collect();
    data.extend([
        (20000, 0x5056),
        (20001, 1800),
        (20002, 65535),
        (20003, 65535),
        (20004, 10101),
        (20005, 23204),
        (20006, 10414),
        (15205, 1805),
        (15206, 512),
        (15207, 235),
        (15208, 1200),
        (25201, 2),
        (25205, 512),
        (25214, (-350i16) as u16),
        (25215, 1600),
        (25225, 5001),
        (25274, (-12i16) as u16),
        (25277, 5200),
    ]);
    data
}
fn request(address: u16, count: u16) -> Vec<u8> {
    let mut p = vec![4, 3];
    p.extend(address.to_be_bytes());
    p.extend(count.to_be_bytes());
    frame(&p)
}
fn response(slave: u8, address: u16, count: u16) -> Vec<u8> {
    let data = data();
    let mut p = vec![slave, 3, (count * 2) as u8];
    for a in address..address + count {
        p.extend(data.get(&a).unwrap_or(&0).to_be_bytes());
    }
    frame(&p)
}

struct Emulator {
    path: String,
    _slave: std::fs::File,
    stop: Arc<AtomicBool>,
    mode: Arc<AtomicU8>, // 0: passive stream, 1: request/reply, 2: silent
    fault: Arc<AtomicU8>,
    transmissions: Arc<Mutex<Vec<u8>>>,
    worker: Option<thread::JoinHandle<()>>,
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl Emulator {
    fn new(mode: u8) -> Self {
        let guard = serial_test();
        let (mut master, mut slave) = TTYPort::pair().unwrap();
        slave.set_exclusive(false).unwrap();
        let path = slave.name().unwrap();
        // Keep the PTY alive without the advisory flock held by a TTYPort.
        let hold = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        drop(slave);
        master.set_timeout(Duration::from_millis(5)).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stream_mode = Arc::new(AtomicU8::new(mode));
        let fault = Arc::new(AtomicU8::new(0));
        let transmissions = Arc::new(Mutex::new(Vec::new()));
        let (done, behavior, errors, host) = (
            stop.clone(),
            stream_mode.clone(),
            fault.clone(),
            transmissions.clone(),
        );
        let worker = thread::spawn(move || {
            let mut pending = Vec::new();
            let mut last = Instant::now() - Duration::from_secs(1);
            while !done.load(Ordering::Relaxed) {
                let mode = behavior.load(Ordering::Relaxed);
                if mode == 0 && last.elapsed() > Duration::from_millis(80) {
                    let mut frames = vec![
                        frame(&[4, 16, 0, 101, 0, 1, 2, 0, 1]),
                        frame(&[4, 16, 0, 101, 0, 1]),
                    ];
                    for (address, count) in [(20000, 9), (15201, 21), (25201, 80), (10101, 24)] {
                        frames.push(request(address, count));
                        frames.push(response(4, address, count));
                    }
                    for packet in frames {
                        master.write_all(&packet[..3]).unwrap();
                        thread::sleep(Duration::from_millis(1));
                        master.write_all(&packet[3..]).unwrap();
                        thread::sleep(Duration::from_millis(2));
                    }
                    last = Instant::now();
                }
                let mut bytes = [0u8; 256];
                if let Ok(n) = master.read(&mut bytes)
                    && n > 0
                {
                    host.lock().unwrap().extend_from_slice(&bytes[..n]);
                    pending.extend_from_slice(&bytes[..n]);
                }
                while pending.len() >= 8 {
                    let packet: Vec<_> = pending.drain(..8).collect();
                    assert_eq!(must_solar_bridge::protocol::crc16(&packet), 0);
                    assert_eq!(packet[1], 3, "backend must never transmit a settings write");
                    if mode != 1 {
                        continue;
                    }
                    let address = u16::from_be_bytes([packet[2], packet[3]]);
                    let count = u16::from_be_bytes([packet[4], packet[5]]);
                    let fault = errors.load(Ordering::Relaxed);
                    let mut reply = response(if fault == 2 { 5 } else { 4 }, address, count);
                    match fault {
                        1 => {
                            let last = reply.len() - 1;
                            reply[last] ^= 1;
                        }
                        3 => reply = frame(&[4, 0x83, 2]),
                        4 => reply.truncate(4),
                        5 => {
                            reply[1] = 4;
                            let end = reply.len() - 2;
                            reply = frame(&reply[..end]);
                        }
                        6 => {
                            reply[2] -= 2;
                            let end = reply.len() - 2;
                            reply = frame(&reply[..end]);
                        }
                        _ => {}
                    }
                    master.write_all(&reply[..2]).unwrap();
                    thread::sleep(Duration::from_millis(2));
                    master.write_all(&reply[2..]).unwrap();
                }
            }
        });
        Self {
            path,
            _slave: hold,
            stop,
            mode: stream_mode,
            fault,
            transmissions,
            worker: Some(worker),
            _guard: guard,
        }
    }
    fn config(&self, mode: Mode) -> Config {
        Config {
            port: self.path.clone(),
            baud: 19200,
            slave: 4,
            timeout: Duration::from_millis(150),
            listen_timeout: Duration::from_millis(800),
            probe_time: Duration::from_millis(100),
            gap: Duration::from_millis(2),
            mode,
        }
    }
}
impl Drop for Emulator {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if self.worker.take().unwrap().join().is_err() && !thread::panicking() {
            panic!("emulated inverter worker failed");
        }
    }
}

#[test]
fn passive_and_auto_receive_fresh_samples_without_host_transmissions() {
    for mode in [Mode::Listen, Mode::Auto] {
        let emulator = Emulator::new(0);
        let mut reader =
            Reader::new(emulator.config(mode), Arc::new(AtomicBool::new(false))).unwrap();
        let id = telemetry::identify(&mut reader).unwrap();
        telemetry::check_identity(&id).unwrap();
        let a = telemetry::poll(&mut reader, &id).unwrap();
        let b = telemetry::poll(&mut reader, &id).unwrap();
        assert_eq!(a.transport_mode, "listen");
        assert_eq!(a.values["battery_voltage_v"], 51.2);
        assert_eq!(a.values["load_power_w"], 1600);
        assert_eq!(a.raw_registers.len(), 100);
        assert!(b.timestamp > a.timestamp);
        assert!(emulator.transmissions.lock().unwrap().is_empty());
    }
}

#[test]
fn polling_and_auto_fallback_send_the_exact_original_read_requests() {
    for mode in [Mode::Poll, Mode::Auto] {
        let emulator = Emulator::new(1);
        let mut reader =
            Reader::new(emulator.config(mode), Arc::new(AtomicBool::new(false))).unwrap();
        let id = telemetry::identify(&mut reader).unwrap();
        let sample = telemetry::poll(&mut reader, &id).unwrap();
        assert_eq!(sample.transport_mode, "poll");
        assert_eq!(sample.values["grid_power_w"], -350);
        let expected = [request(20000, 7), request(15201, 21), request(25201, 79)].concat();
        assert_eq!(*emulator.transmissions.lock().unwrap(), expected);
    }
}

#[test]
fn bad_frames_timeout_and_modbus_exceptions_reject_then_reconnect() {
    let emulator = Emulator::new(1);
    let mut reader = Reader::new(
        emulator.config(Mode::Poll),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    for fault in 1..=6 {
        emulator.fault.store(fault, Ordering::Relaxed);
        assert!(reader.read_registers(20000, 7).is_err(), "fault {fault}");
        emulator.fault.store(0, Ordering::Relaxed);
        assert_eq!(telemetry::identify(&mut reader).unwrap().machine_type, 1800);
    }
}

#[test]
fn cancelled_and_invalid_reads_do_not_transmit() {
    let emulator = Emulator::new(1);
    let stop = Arc::new(AtomicBool::new(false));
    let mut reader = Reader::new(emulator.config(Mode::Poll), stop.clone()).unwrap();
    for (a, n) in [(0, 0), (0, 126), (65535, 2)] {
        assert!(reader.read_registers(a, n).is_err());
    }
    stop.store(true, Ordering::Relaxed);
    assert!(reader.read_registers(20000, 7).is_err());
    assert!(emulator.transmissions.lock().unwrap().is_empty());
}

#[test]
fn a_second_reader_cannot_open_the_owned_serial_port() {
    let emulator = Emulator::new(0);
    let mut first = Reader::new(
        emulator.config(Mode::Listen),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    telemetry::identify(&mut first).unwrap();
    let mut second = Reader::new(
        emulator.config(Mode::Listen),
        Arc::new(AtomicBool::new(false)),
    )
    .unwrap();
    assert!(second.read_registers(20000, 7).is_err());
    assert!(emulator.transmissions.lock().unwrap().is_empty());
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn get(port: u16, path: &str, method: &str) -> (u16, serde_json::Value, String) {
    let mut stream = TcpStream::connect_timeout(
        &format!("127.0.0.1:{port}").parse().unwrap(),
        Duration::from_millis(200),
    )
    .unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    write!(stream,"{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").unwrap();
    let mut text = String::new();
    stream.read_to_string(&mut text).unwrap();
    let (header, body) = text.split_once("\r\n\r\n").unwrap();
    (
        header.split_whitespace().nth(1).unwrap().parse().unwrap(),
        serde_json::from_str(body).unwrap(),
        header.into(),
    )
}
fn until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("Timed out waiting for state transition");
}

#[test]
fn binary_http_startup_live_loss_recovery_and_sigterm() {
    let emulator = Emulator::new(2);
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = socket.local_addr().unwrap().port();
    drop(socket);
    let child = Command::new(env!("CARGO_BIN_EXE_must-solar-bridge"))
        .args([
            "serve",
            "--port",
            &emulator.path,
            "--mode",
            "listen",
            "--listen-timeout",
            "0.4",
            "--timeout",
            "0.1",
            "--interval",
            "0.1",
            "--http-port",
            &port.to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut child = ChildGuard(child);
    until(|| TcpStream::connect(("127.0.0.1", port)).is_ok());
    assert_eq!(get(port, "/health", "GET").0, 503);
    emulator.mode.store(0, Ordering::Relaxed);
    until(|| get(port, "/health", "GET").0 == 200);
    let (code, body, headers) = get(port, "/api/live", "GET");
    assert_eq!(code, 200);
    assert_eq!(body["sample"]["values"]["load_power_w"], 1600);
    assert_eq!(body["sample"]["transport_mode"], "listen");
    assert!(headers.to_lowercase().contains("cache-control: no-store"));
    assert!(get(port, "/health", "GET").1.get("sample").is_none());
    assert_eq!(get(port, "/missing", "GET").0, 404);
    assert_eq!(get(port, "/api/live", "POST").0, 405);
    emulator.mode.store(2, Ordering::Relaxed);
    until(|| get(port, "/health", "GET").0 == 503);
    let (_, body, _) = get(port, "/api/live", "GET");
    assert!(!body["sample"].is_null());
    assert_eq!(body["live"], false);
    emulator.mode.store(0, Ordering::Relaxed);
    until(|| get(port, "/health", "GET").0 == 200);
    assert!(emulator.transmissions.lock().unwrap().is_empty());
    Command::new("/bin/kill")
        .args(["-TERM", &child.0.id().to_string()])
        .status()
        .unwrap();
    until(|| child.0.try_wait().unwrap().is_some());
    assert!(child.0.wait().unwrap().success());
}

#[test]
fn cli_read_auto_and_listen_print_compatible_json() {
    let emulator = Emulator::new(0);
    for mode in ["listen", "auto"] {
        let result = Command::new(env!("CARGO_BIN_EXE_must-solar-bridge"))
            .args([
                "read",
                "--port",
                &emulator.path,
                "--mode",
                mode,
                "--listen-timeout",
                "1",
            ])
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let body: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
        assert_eq!(body["transport_mode"], "listen");
        assert_eq!(body["values"]["load_power_w"], 1600);
    }
    assert!(emulator.transmissions.lock().unwrap().is_empty());
}

#[test]
fn cli_rejects_invalid_settings_before_opening_device() {
    let _guard = serial_test();
    for (flag, value) in [
        ("--slave", "0"),
        ("--baud", "0"),
        ("--timeout", "NaN"),
        ("--timeout", "inf"),
        ("--listen-timeout", "-1"),
    ] {
        let result = Command::new(env!("CARGO_BIN_EXE_must-solar-bridge"))
            .args(["read", "--port", "/dev/nonexistent", flag, value])
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(2));
    }
}

#[test]
fn missing_serial_device_stays_responsive_and_retries_with_backoff() {
    let _guard = serial_test();
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = socket.local_addr().unwrap().port();
    drop(socket);
    let process = Command::new(env!("CARGO_BIN_EXE_must-solar-bridge"))
        .args([
            "serve",
            "--port",
            "/dev/nonexistent-solar-test-device",
            "--mode",
            "listen",
            "--interval",
            "0.1",
            "--http-port",
            &port.to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut child = ChildGuard(process);
    until(|| TcpStream::connect(("127.0.0.1", port)).is_ok());
    thread::sleep(Duration::from_millis(350));
    let (code, body, _) = get(port, "/health", "GET");
    assert_eq!(code, 503);
    assert_eq!(body["live"], false);
    Command::new("/bin/kill")
        .args(["-TERM", &child.0.id().to_string()])
        .status()
        .unwrap();
    until(|| child.0.try_wait().unwrap().is_some());
    assert!(child.0.wait().unwrap().success());
    let mut log = String::new();
    child
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut log)
        .unwrap();
    let failures = log.lines().filter(|line| line.contains("WARNING")).count();
    assert!(
        (1..=8).contains(&failures),
        "serial retry loop must back off: {failures} warnings"
    );
}
