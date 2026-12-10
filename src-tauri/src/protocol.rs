use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead, KeyInit, Payload},
};
use std::net::Ipv4Addr;

pub const GROUP: Ipv4Addr = Ipv4Addr::new(239, 255, 73, 21);
pub const PORT: u16 = 45873;
pub const FRAME_SAMPLES: usize = 480;
pub const CHANNELS: usize = 2;
pub const PCM_SAMPLES: usize = FRAME_SAMPLES * CHANNELS;
pub const MAX_PACKET: usize = 1400;
const MAGIC: &[u8; 4] = b"AS01";
const HEADER: usize = 4 + 1 + 16 + 8;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Discover = 1,
    Advertise = 2,
    Audio = 3,
}

pub struct Packet {
    pub kind: Kind,
    pub stream: [u8; 16],
    pub sequence: u64,
    pub payload: Vec<u8>,
}

pub struct Wire {
    cipher: XChaCha20Poly1305,
    stream: [u8; 16],
    sequence: u64,
}

pub fn random_id() -> Result<[u8; 16], String> {
    let mut id = [0; 16];
    getrandom::fill(&mut id).map_err(|e| e.to_string())?;
    Ok(id)
}

pub fn new_key() -> Result<String, String> {
    let mut key = [0; 32];
    getrandom::fill(&mut key).map_err(|e| e.to_string())?;
    Ok(key.iter().map(|b| format!("{b:02x}")).collect())
}

fn parse_key(text: &str) -> Result<[u8; 32], String> {
    if text.len() != 64 || !text.is_ascii() {
        return Err("Use a generated 64-character pairing key on both devices.".into());
    }
    let mut key = [0; 32];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16)
            .map_err(|_| "Pairing key must contain only hexadecimal characters.")?;
    }
    Ok(key)
}

impl Wire {
    pub fn id(&self) -> [u8; 16] {
        self.stream
    }

    pub fn new(key: &str) -> Result<Self, String> {
        Ok(Self {
            cipher: XChaCha20Poly1305::new((&parse_key(key)?).into()),
            stream: random_id()?,
            sequence: 0,
        })
    }

    pub fn seal(&mut self, kind: Kind, payload: &[u8]) -> Result<Vec<u8>, String> {
        if payload.len() + HEADER + 16 > MAX_PACKET {
            return Err("Audio packet exceeds the LAN MTU budget.".into());
        }
        self.sequence = self.sequence.checked_add(1).ok_or("Stream exhausted.")?;
        let mut header = Vec::from(MAGIC.as_slice());
        header.push(kind as u8);
        header.extend_from_slice(&self.stream);
        header.extend_from_slice(&self.sequence.to_be_bytes());
        let encrypted = self
            .cipher
            .encrypt(
                XNonce::from_slice(&header[5..HEADER]),
                Payload {
                    msg: payload,
                    aad: &header,
                },
            )
            .map_err(|_| "Packet encryption failed.")?;
        header.extend(encrypted);
        Ok(header)
    }

    pub fn open(&self, bytes: &[u8]) -> Option<Packet> {
        if bytes.len() < HEADER + 16 || bytes.len() > MAX_PACKET || &bytes[..4] != MAGIC {
            return None;
        }
        let kind = match bytes[4] {
            1 => Kind::Discover,
            2 => Kind::Advertise,
            3 => Kind::Audio,
            _ => return None,
        };
        let payload = self
            .cipher
            .decrypt(
                XNonce::from_slice(&bytes[5..HEADER]),
                Payload {
                    msg: &bytes[HEADER..],
                    aad: &bytes[..HEADER],
                },
            )
            .ok()?;
        Some(Packet {
            kind,
            stream: bytes[5..21].try_into().ok()?,
            sequence: u64::from_be_bytes(bytes[21..HEADER].try_into().ok()?),
            payload,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authenticated_roundtrip_rejects_tampering_and_wrong_key() {
        let key = new_key().unwrap();
        let mut sender = Wire::new(&key).unwrap();
        let receiver = Wire::new(&key).unwrap();
        let mut bytes = sender.seal(Kind::Audio, &[1, 2, 3]).unwrap();
        let packet = receiver.open(&bytes).unwrap();
        assert_eq!(packet.payload, [1, 2, 3]);
        assert_eq!(packet.sequence, 1);
        assert!(
            Wire::new(&new_key().unwrap())
                .unwrap()
                .open(&bytes)
                .is_none()
        );
        bytes[4] = Kind::Advertise as u8;
        assert!(receiver.open(&bytes).is_none());
    }

    #[test]
    fn invalid_keys_and_packet_sizes_are_rejected() {
        assert!(Wire::new("short pin").is_err());
        assert!(Wire::new(&"é".repeat(32)).is_err());
        let mut wire = Wire::new(&new_key().unwrap()).unwrap();
        assert!(wire.seal(Kind::Audio, &[0; MAX_PACKET]).is_err());
        for size in 0..49 {
            assert!(wire.open(&vec![0; size]).is_none());
        }
    }

    #[test]
    fn nonce_changes_for_each_packet_and_session() {
        let key = new_key().unwrap();
        let mut first = Wire::new(&key).unwrap();
        let mut second = Wire::new(&key).unwrap();
        let a = first.seal(Kind::Discover, &[]).unwrap();
        let b = first.seal(Kind::Discover, &[]).unwrap();
        let c = second.seal(Kind::Discover, &[]).unwrap();
        assert_ne!(&a[5..33], &b[5..33]);
        assert_ne!(&a[5..33], &c[5..33]);
    }
}
