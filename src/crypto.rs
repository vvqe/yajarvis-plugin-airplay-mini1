//! Криптография AirPlay: ключ AirPort (AirPlay 1), HAP-сопряжение и шифрование каналов (AirPlay 2).
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce, aead::{Aead, Payload}};
use num_bigint::BigUint;
use rsa::{Oaep, Pkcs1v15Sign, RsaPrivateKey, pkcs1::DecodeRsaPrivateKey};
use sha2::{Digest, Sha512};

pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    getrandom::getrandom(&mut b).expect("random");
    b
}

pub fn hkdf(secret: &[u8], salt: &str, info: &str) -> [u8; 32] {
    let mut out = [0; 32];
    hkdf::Hkdf::<Sha512>::new(Some(salt.as_bytes()), secret).expand(info.as_bytes(), &mut out).unwrap();
    out
}

// ------------------------------------------------------------------ AirPlay 1

pub struct AirPort(RsaPrivateKey);

impl AirPort {
    pub fn new() -> Self {
        Self(RsaPrivateKey::from_pkcs1_pem(include_str!("airport.pem")).expect("AirPort key"))
    }
    /// Ответ на Apple-Challenge: подпись «вызов | IP | MAC», дополненных нулями до 32 байт.
    pub fn answer(&self, challenge: &[u8], ip: &[u8], mac: &[u8; 6]) -> Option<Vec<u8>> {
        if challenge.len() > 16 {
            return None;
        }
        let mut msg = [challenge, ip, mac].concat();
        if msg.len() < 32 {
            msg.resize(32, 0);
        }
        self.0.sign(Pkcs1v15Sign::new_unprefixed(), &msg).ok()
    }
    pub fn aes_key(&self, encrypted: &[u8]) -> Option<[u8; 16]> {
        self.0.decrypt(Oaep::new::<sha1::Sha1>(), encrypted).ok()?.try_into().ok()
    }
    #[cfg(test)]
    pub fn public(&self) -> rsa::RsaPublicKey {
        self.0.to_public_key()
    }
}

/// AES-CBC каждого пакета AirPlay 1: IV всегда исходный, неполный хвост не зашифрован.
pub fn aes_cbc_decrypt(key: &[u8; 16], iv: &[u8; 16], data: &mut [u8]) {
    use cbc::cipher::{BlockDecryptMut, KeyIvInit, generic_array::GenericArray};
    let mut dec = cbc::Decryptor::<aes::Aes128>::new(key.into(), iv.into());
    for block in data.chunks_exact_mut(16) {
        dec.decrypt_block_mut(GenericArray::from_mut_slice(block));
    }
}

// ------------------------------------------------------------------ AirPlay 2

fn aead(key: &[u8; 32]) -> ChaCha20Poly1305 {
    ChaCha20Poly1305::new(key.into())
}

pub fn seal(key: &[u8; 32], nonce8: &[u8; 8], data: &[u8], aad: &[u8]) -> Vec<u8> {
    let mut n = [0; 12];
    n[4..].copy_from_slice(nonce8);
    aead(key).encrypt(Nonce::from_slice(&n), Payload { msg: data, aad }).expect("seal")
}

pub fn open(key: &[u8; 32], nonce8: &[u8], data: &[u8], aad: &[u8]) -> Option<Vec<u8>> {
    let mut n = [0; 12];
    n[4..].copy_from_slice(nonce8.get(..8)?);
    aead(key).decrypt(Nonce::from_slice(&n), Payload { msg: data, aad }).ok()
}

/// Одно направление шифрованного канала HAP: записи «длина LE | шифротекст | тег».
pub struct Channel {
    key: [u8; 32],
    count: u64,
}

impl Channel {
    pub fn new(secret: &[u8], salt: &str, info: &str) -> Self {
        Self { key: hkdf(secret, salt, info), count: 0 }
    }
    pub fn encrypt(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len() + 18 * (data.len() / 1024 + 1));
        for part in data.chunks(1024) {
            let len = (part.len() as u16).to_le_bytes();
            out.extend_from_slice(&len);
            out.extend(seal(&self.key, &self.count.to_le_bytes(), part, &len));
            self.count += 1;
        }
        out
    }
    /// Достаёт из `raw` одну целую запись. `Ok(None)` — данных пока мало.
    pub fn decrypt(&mut self, raw: &mut Vec<u8>) -> Result<Option<Vec<u8>>, &'static str> {
        if raw.len() < 2 {
            return Ok(None);
        }
        let n = u16::from_le_bytes([raw[0], raw[1]]) as usize;
        if n == 0 || n > 1024 {
            return Err("неверная длина записи");
        }
        if raw.len() < n + 18 {
            return Ok(None);
        }
        let plain = open(&self.key, &self.count.to_le_bytes(), &raw[2..n + 18], &raw[..2]).ok_or("запись не расшифрована")?;
        self.count += 1;
        raw.drain(..n + 18);
        Ok(Some(plain))
    }
}

// SRP-6a из HomeKit: группа 3072 бита, SHA-512, имя Pair-Setup.
const N3072: &str = "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7EDEE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3DC2007CB8A163BF0598DA48361C55D39A69163FA8FD24CF5F83655D23DCA3AD961C62F356208552BB9ED529077096966D670C354E4ABC9804F1746C08CA18217C32905E462E36CE3BE39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF6955817183995497CEA956AE515D2261898FA051015728E5A8AAAC42DAD33170D04507A33A85521ABDF1CBA64ECFB850458DBEF0A8AEA71575D060C7DB3970F85A6E1E4C7ABF5AE8CDB0933D71E8C94E04A25619DCEE3D2261AD2EE6BF12FFA06D98A0864D87602733EC86A64521F2B18177B200CBBE117577A615D6C770988C0BAD946E208E24FA074E5AB3143DB5BFCE0FD108E4B82D120A93AD2CAFFFFFFFFFFFFFFFF";

fn sha512(parts: &[&[u8]]) -> Vec<u8> {
    let mut h = Sha512::new();
    for p in parts {
        h.update(p);
    }
    h.finalize().to_vec()
}

fn pad384(n: &BigUint) -> Vec<u8> {
    let b = n.to_bytes_be();
    let mut out = vec![0; 384 - b.len()];
    out.extend(b);
    out
}

pub struct Srp {
    n: BigUint,
    v: BigUint,
    b: BigUint,
    pub salt: [u8; 16],
    pub public: Vec<u8>,
}

impl Srp {
    pub fn new(pin: &str) -> Self {
        let n = BigUint::parse_bytes(N3072.as_bytes(), 16).unwrap();
        let g = BigUint::from(5u8);
        let salt = random::<16>();
        let x = sha512(&[&salt, &sha512(&[b"Pair-Setup:", pin.as_bytes()])]);
        let v = g.modpow(&BigUint::from_bytes_be(&x), &n);
        let k = BigUint::from_bytes_be(&sha512(&[&pad384(&n), &pad384(&g)]));
        loop {
            let b = BigUint::from_bytes_be(&random::<32>());
            let public = ((&k * &v + g.modpow(&b, &n)) % &n).to_bytes_be();
            // Ведущий ноль разные реализации хешируют по-разному — просто берём другое число.
            if public.len() == 384 {
                return Self { n, v, b, salt, public };
            }
        }
    }
    /// Проверяет доказательство отправителя, возвращает (ключ сеанса, наше доказательство).
    pub fn verify(&self, a_pub: &[u8], proof: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
        let a = BigUint::from_bytes_be(a_pub);
        if a_pub.len() > 384 || &a % &self.n == BigUint::ZERO {
            return None;
        }
        let u = BigUint::from_bytes_be(&sha512(&[&pad384(&a), &self.public]));
        let s = (&a * self.v.modpow(&u, &self.n)).modpow(&self.b, &self.n);
        let key = sha512(&[&s.to_bytes_be()]);
        let hn = sha512(&[&pad384(&self.n)]);
        let hg = sha512(&[&[5]]);
        let xor: Vec<u8> = hn.iter().zip(&hg).map(|(a, b)| a ^ b).collect();
        let m1 = sha512(&[&xor, &sha512(&[b"Pair-Setup"]), &self.salt, a_pub, &self.public, &key]);
        let same = m1.len() == proof.len() && m1.iter().zip(proof).fold(0, |d, (a, b)| d | (a ^ b)) == 0;
        same.then(|| (key.clone(), sha512(&[a_pub, &m1, &key])))
    }
}

/// TLV8 с кусками по 255 байт.
#[derive(Default)]
pub struct Tlv(pub Vec<(u8, Vec<u8>)>);

impl Tlv {
    pub fn parse(mut b: &[u8]) -> Option<Self> {
        let mut out: Vec<(u8, Vec<u8>)> = Vec::new();
        let mut glue = false;
        while !b.is_empty() {
            let (t, n) = (b[0], *b.get(1)? as usize);
            let v = b.get(2..2 + n)?;
            match out.last_mut() {
                Some((last, data)) if glue && *last == t => data.extend_from_slice(v),
                _ => out.push((t, v.to_vec())),
            }
            glue = n == 255;
            b = &b[2 + n..];
        }
        Some(Self(out))
    }
    pub fn get(&self, t: u8) -> &[u8] {
        self.0.iter().find(|(k, _)| *k == t).map_or(&[], |(_, v)| v)
    }
    pub fn byte(&self, t: u8) -> u8 {
        self.get(t).first().copied().unwrap_or(0)
    }
    pub fn with(mut self, t: u8, v: impl Into<Vec<u8>>) -> Self {
        self.0.push((t, v.into()));
        self
    }
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (t, v) in &self.0 {
            if v.is_empty() {
                out.extend([*t, 0]);
            }
            for part in v.chunks(255) {
                out.extend([*t, part.len() as u8]);
                out.extend_from_slice(part);
            }
        }
        out
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Сторона отправителя SRP для проверок и тестового отправителя.
    pub fn srp_client(salt: &[u8], b_pub: &[u8], pin: &str) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let n = BigUint::parse_bytes(N3072.as_bytes(), 16).unwrap();
        let g = BigUint::from(5u8);
        let a = BigUint::from_bytes_be(&random::<32>());
        let a_pub = pad384(&g.modpow(&a, &n));
        let b = BigUint::from_bytes_be(b_pub);
        let u = BigUint::from_bytes_be(&sha512(&[&a_pub, b_pub]));
        let x = BigUint::from_bytes_be(&sha512(&[salt, &sha512(&[b"Pair-Setup:", pin.as_bytes()])]));
        let k = BigUint::from_bytes_be(&sha512(&[&pad384(&n), &pad384(&g)]));
        let base = (&b + &n * &k - &k * g.modpow(&x, &n)) % &n;
        let s = base.modpow(&(&a + &u * &x), &n);
        let key = sha512(&[&s.to_bytes_be()]);
        let xor: Vec<u8> = sha512(&[&pad384(&n)]).iter().zip(&sha512(&[&[5]])).map(|(a, b)| a ^ b).collect();
        let m1 = sha512(&[&xor, &sha512(&[b"Pair-Setup"]), salt, &a_pub, b_pub, &key]);
        (a_pub, m1, key)
    }

    #[test]
    fn srp_agrees_and_rejects_wrong_pin() {
        let server = Srp::new("3939");
        let (a, m1, key) = srp_client(&server.salt, &server.public, "3939");
        let (k2, _) = server.verify(&a, &m1).unwrap();
        assert_eq!(key, k2);
        let (a, m1, _) = srp_client(&server.salt, &server.public, "0000");
        assert!(server.verify(&a, &m1).is_none());
        assert!(server.verify(&[0; 384], &m1).is_none());
    }

    #[test]
    fn channel_roundtrip_in_pieces() {
        let (mut a, mut b) = (Channel::new(b"k", "s", "i"), Channel::new(b"k", "s", "i"));
        let msg = vec![7u8; 3000];
        let wire = a.encrypt(&msg);
        let (mut raw, mut got) = (Vec::new(), Vec::new());
        for part in wire.chunks(100) {
            raw.extend_from_slice(part);
            while let Some(p) = b.decrypt(&mut raw).unwrap() {
                got.extend(p);
            }
        }
        assert_eq!(got, msg);
        let mut bad = a.encrypt(b"x");
        bad[3] ^= 1;
        assert!(b.decrypt(&mut bad).is_err());
    }

    #[test]
    fn airport_key_and_tlv() {
        let k = AirPort::new();
        let sig = k.answer(&[1; 16], &[192, 168, 1, 2], &[1, 2, 3, 4, 5, 6]).unwrap();
        let mut msg = [&[1u8; 16][..], &[192, 168, 1, 2], &[1, 2, 3, 4, 5, 6]].concat();
        msg.resize(32, 0);
        k.public().verify(Pkcs1v15Sign::new_unprefixed(), &msg, &sig).unwrap();
        let t = Tlv::default().with(3, vec![9; 384]).with(6, [2]);
        let p = Tlv::parse(&t.encode()).unwrap();
        assert_eq!((p.get(3).len(), p.byte(6)), (384, 2));
        assert!(Tlv::parse(&[1, 5, 0]).is_none());
    }
}
