use chrono::{DateTime, Utc};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

pub fn crc16(bytes: &[u8]) -> u16 {
    let mut crc = 0xffff_u16;
    for &byte in bytes {
        crc ^= u16::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ if crc & 1 != 0 { 0xa001 } else { 0 };
        }
    }
    crc
}

pub fn frame(payload: &[u8]) -> Vec<u8> {
    let mut result = payload.to_vec();
    result.extend(crc16(payload).to_le_bytes());
    result
}

pub fn word(bytes: &[u8]) -> u16 {
    u16::from_be_bytes([bytes[0], bytes[1]])
}

#[derive(Clone, Copy, Debug)]
pub struct Observation {
    pub instant: Instant,
    pub wall: DateTime<Utc>,
}

impl Observation {
    pub fn now() -> Self {
        Self {
            instant: Instant::now(),
            wall: Utc::now(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Block {
    pub address: u16,
    pub values: Vec<u16>,
    pub sequence: u64,
    pub observed: Observation,
}

#[derive(Clone, Copy)]
enum Kind {
    Request,
    Response,
    Other,
}

pub struct ExchangeDecoder {
    slave: u8,
    response_timeout: Duration,
    buffer: Vec<u8>,
    pending: Option<(u16, u16, Instant)>,
    pub blocks: BTreeMap<(u16, u16), Block>,
    pub read_requests: u64,
    sequence: u64,
}

impl ExchangeDecoder {
    pub fn new(slave: u8, response_timeout: Duration) -> Self {
        Self {
            slave,
            response_timeout,
            buffer: Vec::new(),
            pending: None,
            blocks: BTreeMap::new(),
            read_requests: 0,
            sequence: 0,
        }
    }

    fn accept(&mut self, message: &[u8], kind: Kind, observed: Observation) {
        match (message[1], kind) {
            (3, Kind::Request) => {
                self.pending = Some((word(&message[2..4]), word(&message[4..6]), observed.instant));
                self.read_requests += 1;
            }
            (3, Kind::Response) => {
                let Some((address, count, sent_at)) = self.pending.take() else {
                    return;
                };
                if usize::from(message[2]) != usize::from(count) * 2
                    || observed.instant.saturating_duration_since(sent_at) > self.response_timeout
                {
                    return;
                }
                self.sequence += 1;
                let values = message[3..message.len() - 2]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|bytes| u16::from_be_bytes(*bytes))
                    .collect();
                self.blocks.insert(
                    (address, count),
                    Block {
                        address,
                        values,
                        sequence: self.sequence,
                        observed,
                    },
                );
            }
            _ => self.pending = None,
        }
    }

    pub fn feed(&mut self, bytes: &[u8], observed: Observation) {
        self.buffer.extend_from_slice(bytes);
        let mut offset = 0;
        let mut keep: Option<usize> = None;
        while offset + 2 <= self.buffer.len() {
            if self.buffer[offset] != self.slave {
                offset += 1;
                continue;
            }
            let available = self.buffer.len() - offset;
            let mut candidates = Vec::with_capacity(2);
            match self.buffer[offset + 1] {
                3 => {
                    candidates.push((8, Kind::Request));
                    if available >= 3 {
                        let size = usize::from(self.buffer[offset + 2]);
                        if (2..=250).contains(&size) && size % 2 == 0 {
                            candidates.push((size + 5, Kind::Response));
                        }
                    }
                }
                16 => {
                    candidates.push((8, Kind::Other));
                    if available >= 7 {
                        let count = word(&self.buffer[offset + 4..offset + 6]);
                        let byte_count = usize::from(self.buffer[offset + 6]);
                        if (1..=123).contains(&count) && byte_count == usize::from(count) * 2 {
                            candidates.push((9 + byte_count, Kind::Other));
                        }
                    }
                }
                6 => candidates.push((8, Kind::Other)),
                0x83 | 0x86 | 0x90 => candidates.push((5, Kind::Other)),
                _ => {}
            }
            let mut accepted = false;
            for &(size, kind) in &candidates {
                if size > available {
                    continue;
                }
                let message = &self.buffer[offset..offset + size];
                if crc16(message) != 0 {
                    continue;
                }
                if matches!(kind, Kind::Request) {
                    let address = u32::from(word(&message[2..4]));
                    let count = word(&message[4..6]);
                    if !(1..=125).contains(&count) || address + u32::from(count) > 65536 {
                        continue;
                    }
                }
                let message = message.to_vec();
                self.accept(&message, kind, observed);
                self.buffer.drain(..offset + size);
                offset = 0;
                keep = None;
                accepted = true;
                break;
            }
            if !accepted {
                if candidates.iter().any(|(size, _)| *size > available) {
                    keep = Some(keep.unwrap_or(offset));
                }
                offset += 1;
            }
        }
        let discard = keep.unwrap_or(self.buffer.len().saturating_sub(1));
        self.buffer.drain(..discard);
        if self.buffer.len() > 260 {
            self.buffer.drain(..self.buffer.len() - 260);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request(address: u16, count: u16) -> Vec<u8> {
        let mut p = vec![4, 3];
        p.extend(address.to_be_bytes());
        p.extend(count.to_be_bytes());
        frame(&p)
    }
    fn response(values: &[u16]) -> Vec<u8> {
        let mut p = vec![4, 3, (values.len() * 2) as u8];
        for v in values {
            p.extend(v.to_be_bytes());
        }
        frame(&p)
    }
    #[test]
    fn known_crc_vector() {
        assert_eq!(frame(&[1, 3, 0, 0, 0, 10]), [1, 3, 0, 0, 0, 10, 0xc5, 0xcd]);
    }
    #[test]
    fn fragmented_equal_length_replies_keep_their_addresses() {
        let mut d = ExchangeDecoder::new(4, Duration::from_secs(2));
        let stream = [
            request(20000, 2),
            response(&[1800, 5200]),
            request(10000, 2),
            response(&[123, 456]),
        ]
        .concat();
        for byte in stream {
            d.feed(&[byte], Observation::now());
        }
        assert_eq!(d.blocks[&(20000, 2)].values, [1800, 5200]);
        assert_eq!(d.blocks[&(10000, 2)].values, [123, 456]);
    }
    #[test]
    fn orphan_mismatched_corrupt_and_expired_replies_are_rejected() {
        let mut d = ExchangeDecoder::new(4, Duration::from_millis(5));
        let t = Observation::now();
        d.feed(&response(&[1, 2]), t);
        assert!(d.blocks.is_empty());
        d.feed(&request(20000, 2), t);
        d.feed(&response(&[9]), t);
        d.feed(&response(&[1, 2]), t);
        assert!(d.blocks.is_empty());
        let mut bad = request(20000, 2);
        bad[7] ^= 1;
        d.feed(&bad, t);
        d.feed(&response(&[1, 2]), t);
        assert!(d.blocks.is_empty());
        d.feed(&request(20000, 2), t);
        d.feed(
            &response(&[1, 2]),
            Observation {
                instant: t.instant + Duration::from_secs(1),
                wall: t.wall,
            },
        );
        assert!(d.blocks.is_empty());
    }
    #[test]
    fn write_invalidates_pending_read_and_noise_memory_is_bounded() {
        let mut d = ExchangeDecoder::new(4, Duration::from_secs(2));
        let t = Observation::now();
        d.feed(&request(20000, 2), t);
        d.feed(&frame(&[4, 16, 0, 101, 0, 1, 2, 0, 1]), t);
        d.feed(&response(&[1, 2]), t);
        assert!(d.blocks.is_empty());
        d.feed(&[4, 3, 250].repeat(4000), t);
        assert!(d.buffer.len() <= 260);
    }
}
