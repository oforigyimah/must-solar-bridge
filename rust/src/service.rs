use crate::{
    reader::{Config, Mode, ReadError, Reader, wait},
    telemetry::{self, Sample},
};
use anyhow::{Result, anyhow};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tiny_http::{Header, Method, Response, Server, StatusCode};

pub struct LiveState {
    stale_after: Duration,
    sample: Option<Sample>,
    error: Option<String>,
}

impl LiveState {
    pub fn new(stale_after: Duration) -> Self {
        Self {
            stale_after,
            sample: None,
            error: Some("Waiting for first inverter reading".into()),
        }
    }
    pub fn success(&mut self, sample: Sample) {
        self.sample = Some(sample);
        self.error = None;
    }
    pub fn failure(&mut self, error: String) {
        self.error = Some(error);
    }
    pub fn snapshot(&self, include_sample: bool) -> (u16, Value) {
        let age = self.sample.as_ref().map(|sample| sample.observed.elapsed());
        let live = self.error.is_none() && age.is_some_and(|age| age <= self.stale_after);
        let error = self.error.clone().or_else(|| {
            if live {
                None
            } else {
                Some("Reading is stale".into())
            }
        });
        let mut result = json!({"live":live,"age_seconds":age.map(|age|(age.as_secs_f64()*1000.0).round()/1000.0),"error":error});
        if include_sample {
            result["sample"] = json!(self.sample);
        }
        (if live { 200 } else { 503 }, result)
    }
}

fn collect(
    config: Config,
    state: Arc<Mutex<LiveState>>,
    stop: Arc<AtomicBool>,
    interval: Duration,
) -> Result<()> {
    let mut reader = Reader::new(config, stop.clone())?;
    let mut identity = None;
    while !stop.load(Ordering::Relaxed) {
        let start = Instant::now();
        let result = (|| {
            if identity.is_none() {
                let id = telemetry::identify(&mut reader)?;
                telemetry::check_identity(&id)?;
                identity = Some(id);
            }
            telemetry::poll(
                &mut reader,
                identity.as_ref().expect("identity established"),
            )
        })();
        let succeeded = result.is_ok();
        match result {
            Ok(sample) => state.lock().expect("state mutex").success(sample),
            Err(ReadError::Cancelled) => break,
            Err(error) => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let message = error.to_string();
                state.lock().expect("state mutex").failure(message.clone());
                eprintln!("WARNING Inverter reading failed: {message}");
                reader.reset();
                identity = None;
            }
        }
        // The serial stream itself paces listen mode, and each block must be new.
        // Staying in receive avoids timestamping data after it sat in a USB queue.
        use crate::reader::Registers;
        let delay = if succeeded && reader.mode() == Mode::Listen {
            Duration::ZERO
        } else {
            interval
                .saturating_sub(start.elapsed())
                .max(Duration::from_millis(100))
        };
        if wait(&stop, delay).is_err() {
            break;
        }
    }
    Ok(())
}

pub fn serve(
    config: Config,
    host: &str,
    http_port: u16,
    interval: Duration,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let mut stale_after = (interval * 3).max(config.timeout * 3 + interval);
    if config.mode != Mode::Poll {
        stale_after = stale_after.max(config.listen_timeout + interval);
    }
    // Bind before starting serial acquisition: an occupied API port never grabs USB.
    let server = Server::http((host, http_port)).map_err(|error| anyhow!(error.to_string()))?;
    let state = Arc::new(Mutex::new(LiveState::new(stale_after)));
    let worker_state = state.clone();
    let worker_stop = stop.clone();
    let worker = thread::spawn(move || collect(config, worker_state, worker_stop, interval));
    eprintln!("INFO Live API: http://{}/api/live", server.server_addr());
    let result = (|| -> Result<()> {
        while !stop.load(Ordering::Relaxed) {
            if worker.is_finished() {
                return Err(anyhow!("Serial acquisition worker stopped unexpectedly"));
            }
            let Some(request) = server.recv_timeout(Duration::from_millis(100))? else {
                continue;
            };
            let (code, payload) = if request.method() != &Method::Get {
                (405, json!({"error":"Only GET is supported"}))
            } else {
                match request.url() {
                    "/health" => state.lock().expect("state mutex").snapshot(false),
                    "/api/live" => state.lock().expect("state mutex").snapshot(true),
                    _ => (404, json!({"error":"Use GET /api/live or GET /health"})),
                }
            };
            let response = Response::from_string(serde_json::to_string(&payload)?)
                .with_status_code(StatusCode(code))
                .with_header(
                    Header::from_bytes("Content-Type", "application/json; charset=utf-8")
                        .expect("static header"),
                )
                .with_header(
                    Header::from_bytes("Cache-Control", "no-store").expect("static header"),
                );
            // A disconnected HTTP client must not stop inverter acquisition.
            let _ = request.respond(response);
        }
        Ok(())
    })();
    stop.store(true, Ordering::Relaxed);
    drop(server);
    let joined = worker
        .join()
        .map_err(|_| anyhow!("Serial acquisition worker panicked"))?;
    joined?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::{PROFILE, Sample, identity_from_words};
    use chrono::Utc;
    fn sample(age: Duration) -> Sample {
        Sample {
            timestamp: Utc::now(),
            observed: Instant::now() - age,
            profile: PROFILE,
            transport_mode: "listen".into(),
            identity: identity_from_words(&[0x5056, 1800, 0, 0, 0, 0, 10414]).unwrap(),
            values: Default::default(),
            original_values: Default::default(),
            raw_registers: Default::default(),
        }
    }
    #[test]
    fn startup_success_failure_recovery_and_source_age() {
        let mut state = LiveState::new(Duration::from_secs(1));
        let (code, body) = state.snapshot(true);
        assert_eq!(code, 503);
        assert!(body["sample"].is_null());
        state.success(sample(Duration::ZERO));
        assert_eq!(state.snapshot(true).0, 200);
        assert!(state.snapshot(false).1.get("sample").is_none());
        state.failure("USB disconnected".into());
        let (code, body) = state.snapshot(true);
        assert_eq!(code, 503);
        assert!(!body["sample"].is_null());
        assert_eq!(body["error"], "USB disconnected");
        state.success(sample(Duration::from_secs(10)));
        assert_eq!(state.snapshot(true).0, 503);
        assert!(state.snapshot(true).1["age_seconds"].as_f64().unwrap() >= 10.0);
        state.success(sample(Duration::ZERO));
        assert_eq!(state.snapshot(true).0, 200);
    }
}
