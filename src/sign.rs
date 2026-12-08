//! a_bogus, Douyin's web request signature.
//!
//! Direct port of the Apache-2.0 Go implementation in MyDouyin's
//! internal/sign (itself ported from Evil0ctal/Douyin_TikTok_Download_API).
//! Order matters everywhere: fields go into the payload by L-number, the
//! payload is masked three bytes at a time, then sealed with the SDK's RC4.

const SALT: &str = "dhzx";
const PAYLOAD_KEY: u8 = 0xD3;
const PAGE_ID: i64 = 6241;
const AID: i64 = 6383;
const FORTNIGHT_EPOCH: i64 = 1_721_836_800_000;

const ALPHABET_S3: &[u8] = b"ckdp1h4ZKsUB80/Mfvw36XIgR25+WQAlEi7NLboqYTOPuzmFjJnryx9HVGDaStCe";
const ALPHABET_S4: &[u8] = b"Dkdpgh2ZmsQB80/MfvV36XI1R45-WUAlEixNLwoqYTOPuzKFjJnry79HbGcaStCe";

const DEFAULT_BROWSER_INFO: &str = "1920|947|1920|1032|1920|1032|1920|1080|Win32";

const NOISE_MASKS: [u8; 3] = [0x91, 0x42, 0x2C];
const DATA_MASKS: [u8; 3] = [0x6E, 0xBD, 0xD3];

const FIELD_ORDER: [usize; 50] = [
    34, 44, 56, 61, 73, 29, 70, 45, 35, 49, 38, 66, 51, 68, 28, 48, 64, 47, 30, 71, 26, 55, 31,
    69, 59, 40, 62, 63, 27, 72, 41, 74, 57, 52, 42, 39, 33, 67, 53, 43, 65, 46, 36, 24, 60, 32,
    79, 80, 84, 85,
];

pub struct Signer {
    browser_info: String,
    browser_info_len: usize,
    ud: [u8; 32],
}

impl Signer {
    pub fn new(user_agent: impl Into<String>) -> Self {
        let user_agent = user_agent.into();
        let encoded = b64(
            &rc4(&[0, 1, 14], &js_bytes(user_agent.trim())),
            ALPHABET_S3,
        );
        Self {
            browser_info: DEFAULT_BROWSER_INFO.to_string(),
            browser_info_len: js_bytes(DEFAULT_BROWSER_INFO).len(),
            ud: sm3(encoded.as_bytes()),
        }
    }

    /// Signs a query string (without a_bogus) and the request body ("" for GET).
    pub fn sign(&self, query: &str, body: &str) -> String {
        self.sign_at(query, body, now_ms())
    }

    fn sign_at(&self, query: &str, body: &str, now: i64) -> String {
        let f = self.fields(query, body, now);

        let mut version = mask_pair(1, 0, -1, -1);
        // Low byte is a free draw, high reports "tripwires intact".
        version.extend(mask_pair(
            1,
            0,
            probe_noise() as i32,
            (fastrand::u32(0..255) & 0x4D | 0xB2) as i32,
        ));

        let mut checksum = 0u8;
        for b in &version {
            checksum ^= b;
        }
        let mut plain: Vec<u8> = Vec::with_capacity(128);
        for n in FIELD_ORDER {
            checksum ^= f[n];
            plain.push(f[n]);
        }
        plain.extend(js_bytes(&self.browser_info));
        plain.extend(js_bytes(&format!("{},", (now + 3) & 0xFF)));
        plain.push(checksum);

        // Header noise: second byte reports "Chrome" (band 0..39).
        let header = mask_pair(3, 82, -1, fastrand::u32(0..40) as i32);
        let frame = expand_noise(&plain);
        let mut sealed_input = version.clone();
        sealed_input.extend(frame);
        let sealed = rc4(&[PAYLOAD_KEY], &sealed_input);

        let mut out = header;
        out.extend(sealed);
        b64(&out, ALPHABET_S4)
    }

    /// The scalar fields, indexed by their L-number.
    fn fields(&self, query: &str, body: &str, now: i64) -> [u8; 128] {
        let qd = digest_twice(query);
        let bd = digest_twice(body);

        let mut f = [0u8; 128];
        f[24] = 41;
        f[26] = ((now - FORTNIGHT_EPOCH) / (1000 * 60 * 60 * 24 * 14)) as u8;
        f[27] = 6;
        f[28] = 3;
        f[35] = 1;
        f[36] = 0;
        f[38] = 0x21;
        f[39] = 0;
        f[66] = 3;
        f[79] = self.browser_info_len as u8;
        f[80] = (self.browser_info_len >> 8) as u8;

        let tail = js_bytes(&format!("{},", (now + 3) & 0xFF));
        f[84] = tail.len() as u8;
        f[85] = (tail.len() >> 8) as u8;

        le(&mut f, 29, now, 6);
        le(&mut f, 44, 14, 4);
        le(&mut f, 40, 0, 4);
        le(&mut f, 60, now - 1, 6);
        le(&mut f, 67, PAGE_ID, 4);
        le(&mut f, 71, AID, 4);

        chain(&mut f, &qd, [48, 49, 51], 9, 18, [3, 11, 12]);
        chain(&mut f, &bd, [52, 53, 55], 10, 19, [4, 8, 9]);
        chain(&mut f, &self.ud, [56, 57, 59], 11, 21, [5, 12, 13]);
        f
    }
}

fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn le(f: &mut [u8; 128], first: usize, v: i64, n: usize) {
    for i in 0..n {
        f[first + i] = ((v >> (8 * i)) & 0xFF) as u8;
    }
}

fn chain(f: &mut [u8; 128], d: &[u8; 32], slots: [usize; 3], i0: usize, i1: usize, canary: [i32; 3]) {
    f[slots[0]] = d[i0];
    f[slots[1]] = d[i1];
    f[slots[2]] = canary_of(d, canary[1], canary[0] as usize, canary[2]);
}

fn digest_twice(text: &str) -> [u8; 32] {
    let mut salted = text.as_bytes().to_vec();
    salted.extend_from_slice(SALT.as_bytes());
    let d = sm3(&salted);
    sm3(&d)
}

/// First digest byte at or after offset that is not the sentinel.
fn canary_of(d: &[u8], sentinel: i32, offset: usize, fallback: i32) -> u8 {
    for &b in &d[offset..] {
        if b as i32 != sentinel {
            return b;
        }
    }
    fallback as u8
}

/// One byte per UTF-16 unit below U+0100, two big-endian bytes above.
fn js_bytes(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for u in s.encode_utf16() {
        if u & 0xFF00 != 0 {
            out.push((u >> 8) as u8);
        }
        out.push(u as u8);
    }
    out
}

fn probe_noise() -> u8 {
    let mut v = fastrand::u32(0..240);
    if v > 109 {
        v += v % 2 + 1;
    }
    v as u8
}

/// Spreads two bytes over four, half of each from noise. low/high < 0 = random.
fn mask_pair(a: u8, b: u8, low: i32, high: i32) -> Vec<u8> {
    let noise = fastrand::u32(0..65535);
    let l = if low < 0 { (noise & 0xFF) as u8 } else { low as u8 };
    let h = if high < 0 {
        ((noise >> 8) & 0xFF) as u8
    } else {
        high as u8
    };
    vec![
        l & 0xAA | a & 0x55,
        l & 0x55 | a & 0xAA,
        h & 0xAA | b & 0x55,
        h & 0x55 | b & 0xAA,
    ]
}

/// Turns each 3 body bytes and 1 noise byte into 4 carrier bytes.
fn expand_noise(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() / 3 * 4 + 4);
    let mut off = 0;
    while off < body.len() {
        let g = &body[off..(off + 3).min(body.len())];
        if g.len() < 3 {
            out.push(g[0]);
            if g.len() > 1 && g[1] != 0 {
                out.push(g[1]);
            }
            break;
        }
        let noise = fastrand::u32(0..1000) as u8;
        for i in 0..3 {
            out.push(noise & NOISE_MASKS[i] | g[i] & DATA_MASKS[i]);
        }
        out.push(
            g[0] & NOISE_MASKS[0] | g[1] & NOISE_MASKS[1] | g[2] & NOISE_MASKS[2],
        );
        off += 3;
    }
    out
}

/// The SDK's RC4 variant: descending S-box seed and a multiplying key schedule.
fn rc4(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut box_: [i32; 256] = [0; 256];
    for i in 0..256 {
        box_[255 - i] = i as i32;
    }
    let mut j = 0i32;
    for i in 0..256 {
        j = (j * box_[i] + j + key[i % key.len()] as i32) % 256;
        box_.swap(i, j as usize);
    }
    let mut out = vec![0u8; data.len()];
    let (mut i, mut j) = (0usize, 0usize);
    for (n, &c) in data.iter().enumerate() {
        i = (i + 1) % 256;
        j = (j + box_[i] as usize) % 256;
        box_.swap(i, j);
        out[n] = c ^ (box_[(box_[i] + box_[j]) as usize % 256] as u8);
    }
    out
}

/// base64 over a custom alphabet with a literal '=' pad.
fn b64(data: &[u8], alphabet: &[u8]) -> String {
    let mut out = Vec::with_capacity(data.len() / 3 * 4 + 4);
    for chunk in data.chunks(3) {
        let mut blk = [0u8; 3];
        blk[..chunk.len()].copy_from_slice(chunk);
        let v = (blk[0] as u32) << 16 | (blk[1] as u32) << 8 | blk[2] as u32;
        for (i, sh) in [18, 12, 6, 0].iter().enumerate() {
            if i <= chunk.len() {
                out.push(alphabet[((v >> sh) & 0x3F) as usize]);
            }
        }
    }
    while out.len() % 4 != 0 {
        out.push(b'=');
    }
    String::from_utf8(out).expect("ascii alphabet")
}

// ---- SM3 (GB/T 32905-2016) -------------------------------------------------

fn p1(x: u32) -> u32 {
    x ^ x.rotate_left(15) ^ x.rotate_left(23)
}

pub fn sm3(msg: &[u8]) -> [u8; 32] {
    let mut state: [u32; 8] = [
        0x7380166F, 0x4914B2B9, 0x172442D7, 0xDA8A0600, 0xA96F30BC, 0x163138AA, 0xE38DEE4D,
        0xB0FB0E4E,
    ];

    let mut padded = msg.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&((msg.len() as u64) * 8).to_be_bytes());

    for block in padded.chunks(64) {
        let mut w = [0u32; 68];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[4 * i],
                block[4 * i + 1],
                block[4 * i + 2],
                block[4 * i + 3],
            ]);
        }
        for j in 16..68 {
            w[j] = p1(w[j - 16] ^ w[j - 9] ^ w[j - 3].rotate_left(15))
                ^ w[j - 13].rotate_left(7)
                ^ w[j - 6];
        }

        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h) = (
            state[0], state[1], state[2], state[3], state[4], state[5], state[6], state[7],
        );
        for j in 0..64 {
            let (t, ff, gg) = if j < 16 {
                (0x79CC4519u32, a ^ b ^ c, e ^ f ^ g)
            } else {
                (0x7A879D8Au32, a & b | a & c | b & c, e & f | !e & g)
            };
            let ss1 = (a.rotate_left(12).wrapping_add(e).wrapping_add(t.rotate_left(j as u32)))
                .rotate_left(7);
            let ss2 = ss1 ^ a.rotate_left(12);
            let tt1 = ff.wrapping_add(d).wrapping_add(ss2).wrapping_add(w[j] ^ w[j + 4]);
            let tt2 = gg.wrapping_add(h).wrapping_add(ss1).wrapping_add(w[j]);
            d = c;
            c = b.rotate_left(9);
            b = a;
            a = tt1;
            h = g;
            g = f.rotate_left(19);
            f = e;
            e = tt2 ^ tt2.rotate_left(9) ^ tt2.rotate_left(17);
        }
        for (i, v) in [a, b, c, d, e, f, g, h].iter().enumerate() {
            state[i] ^= v;
        }
    }

    let mut out = [0u8; 32];
    for (i, v) in state.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sm3_abc() {
        // Standard vector: SM3("abc").
        let d = sm3(b"abc");
        assert_eq!(
            d.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            "66c7f0f462eeedd9d1f2d46bdc10e4e24167c4875cf2f7a2297da02b8f4ba8e0"
        );
    }

    #[test]
    fn signature_shape() {
        let s = Signer::new("Mozilla/5.0");
        let a = s.sign("a=1&b=2", "");
        let b = s.sign("a=1&b=2", "");
        assert!(a.len() > 100, "{a}");
        assert!(a.ends_with("=") || a.len() % 4 == 0);
        assert_ne!(a, b, "noise must vary between calls");
    }
}
