//! Zero-dependency RFC 8032 Ed25519 signature verification and SHA-512.
//!
//! Used by the verified boot chain and PID 1 recovery core to verify signed
//! OS and rescue images without external crates or runtime binaries.

use std::fmt;

/// A 32-byte Ed25519 public key.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PublicKey(pub [u8; 32]);

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PublicKey({})", hex_encode(&self.0))
    }
}

/// A 64-byte Ed25519 signature.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Signature(pub [u8; 64]);

impl fmt::Debug for Signature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Signature({})", hex_encode(&self.0))
    }
}

/// Errors returned while parsing keys or signatures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CryptoError {
    pub message: String,
}

impl CryptoError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CryptoError {}

/// OpenSSL Ed25519 SubjectPublicKeyInfo DER prefix (12 bytes before raw 32-byte key).
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

impl PublicKey {
    /// Parse a public key from either OpenSSL SPKI PEM (`-----BEGIN PUBLIC KEY-----`)
    /// or a 64-character hex string (with optional `ed25519:` prefix).
    pub fn parse(text: &str) -> Result<Self, CryptoError> {
        let trimmed = text.trim();
        if trimmed.contains("BEGIN PUBLIC KEY") {
            let b64: String = trimmed
                .lines()
                .filter(|line| !line.trim().starts_with("-----"))
                .map(str::trim)
                .collect();
            let der = base64_decode(&b64)?;
            if der.len() != 44 || der[..12] != ED25519_SPKI_PREFIX {
                return Err(CryptoError::new(
                    "invalid Ed25519 SPKI public key PEM (expected 44-byte DER)",
                ));
            }
            let mut key = [0u8; 32];
            key.copy_from_slice(&der[12..44]);
            return Ok(Self(key));
        }

        let hex_str = trimmed.strip_prefix("ed25519:").unwrap_or(trimmed);
        let bytes = hex_decode(hex_str)?;
        if bytes.len() != 32 {
            return Err(CryptoError::new(format!(
                "expected 32-byte Ed25519 public key, got {} bytes",
                bytes.len()
            )));
        }
        let mut key = [0u8; 32];
        key.copy_from_slice(&bytes);
        Ok(Self(key))
    }

    pub fn to_hex(&self) -> String {
        hex_encode(&self.0)
    }

    /// Short key fingerprint (first 16 hex chars of SHA-256 of the raw key).
    pub fn key_id(&self) -> String {
        let digest = agentic_core_log::digest(&self.0);
        agentic_core_log::hex(&digest[..8])
    }

    /// Verify an RFC 8032 Ed25519 signature over `message`.
    pub fn verify(&self, message: &[u8], signature: &Signature) -> bool {
        verify(&self.0, message, &signature.0)
    }
}

impl Signature {
    /// Parse a 64-byte signature from hex (with optional `ed25519:` prefix) or raw bytes.
    pub fn parse(text: &str) -> Result<Self, CryptoError> {
        let trimmed = text.trim();
        let hex_str = trimmed.strip_prefix("ed25519:").unwrap_or(trimmed);
        let bytes = hex_decode(hex_str)?;
        if bytes.len() != 64 {
            return Err(CryptoError::new(format!(
                "expected 64-byte Ed25519 signature, got {} bytes",
                bytes.len()
            )));
        }
        let mut sig = [0u8; 64];
        sig.copy_from_slice(&bytes);
        Ok(Self(sig))
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CryptoError> {
        if bytes.len() != 64 {
            return Err(CryptoError::new(format!(
                "expected 64-byte Ed25519 signature, got {} bytes",
                bytes.len()
            )));
        }
        let mut sig = [0u8; 64];
        sig.copy_from_slice(bytes);
        Ok(Self(sig))
    }

    pub fn to_prefixed_hex(&self) -> String {
        format!("ed25519:{}", hex_encode(&self.0))
    }
}

/// Verify an Ed25519 signature per RFC 8032 §5.1.7.
pub fn verify(public_key: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
    let mut r_bytes = [0u8; 32];
    let mut s_bytes = [0u8; 32];
    r_bytes.copy_from_slice(&signature[..32]);
    s_bytes.copy_from_slice(&signature[32..]);

    // Check S < L (reject non-canonical scalars).
    if !scalar_is_canonical(&s_bytes) {
        return false;
    }

    let Some(a_point) = ExtendedPoint::decompress(public_key) else {
        return false;
    };
    let Some(r_point) = ExtendedPoint::decompress(&r_bytes) else {
        return false;
    };

    // h = SHA-512(R || A || M) mod L
    let mut hasher = Sha512::new();
    hasher.update(&r_bytes);
    hasher.update(public_key);
    hasher.update(message);
    let h_digest = hasher.finalize();
    let k = scalar_reduce_mod_l(&h_digest);

    // Check [S]B == R + [k]A
    let lhs = ExtendedPoint::basepoint().scalar_mul(&s_bytes);
    let rhs = r_point.add(&a_point.scalar_mul(&k));
    lhs.equals(&rhs)
}

// ---------------------------------------------------------------------------
// Field arithmetic modulo p = 2^255 - 19 (5 x 51-bit limbs)
// ---------------------------------------------------------------------------

const MASK51: u64 = (1u64 << 51) - 1;

#[derive(Clone, Copy, Debug)]
struct Fe([u64; 5]);

impl Fe {
    const ZERO: Fe = Fe([0, 0, 0, 0, 0]);
    const ONE: Fe = Fe([1, 0, 0, 0, 0]);

    // d = -121665 / 121666 mod p
    const D: Fe = Fe([
        0x0003_4dca_1359_78a3,
        0x0001_a828_3b15_6ebd,
        0x0005_e7a2_6001_c029,
        0x0007_39c6_63a0_3cbb,
        0x0005_2036_cee2_b6ff,
    ]);

    // 2 * d mod p
    const D2: Fe = Fe([
        0x0006_9b94_26b2_f159,
        0x0003_5050_762a_dd7a,
        0x0003_cf44_c003_8052,
        0x0006_738c_c740_7977,
        0x0002_406d_9dc5_6dff,
    ]);

    // sqrt(-1) = 2^((p-1)/4) mod p
    const SQRT_M1: Fe = Fe([
        0x0006_1b27_4a0e_a0b0,
        0x0000_d5a5_fc8f_189d,
        0x0007_ef5e_9cbd_0c60,
        0x0007_8595_a680_4c9e,
        0x0002_b832_4804_fc1d,
    ]);

    fn from_bytes(bytes: &[u8; 32]) -> Fe {
        let load8 = |offset: usize| -> u64 {
            u64::from_le_bytes([
                bytes[offset],
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
                bytes[offset + 4],
                bytes[offset + 5],
                bytes[offset + 6],
                bytes[offset + 7],
            ])
        };
        let l0 = load8(0) & MASK51;
        let l1 = (load8(6) >> 3) & MASK51;
        let l2 = (load8(12) >> 6) & MASK51;
        let l3 = (load8(19) >> 1) & MASK51;
        let l4 = (load8(24) >> 12) & MASK51;
        Fe([l0, l1, l2, l3, l4])
    }

    fn reduce(mut self) -> Fe {
        let mut c = self.0[0] >> 51;
        self.0[0] &= MASK51;
        self.0[1] += c;
        c = self.0[1] >> 51;
        self.0[1] &= MASK51;
        self.0[2] += c;
        c = self.0[2] >> 51;
        self.0[2] &= MASK51;
        self.0[3] += c;
        c = self.0[3] >> 51;
        self.0[3] &= MASK51;
        self.0[4] += c;
        c = self.0[4] >> 51;
        self.0[4] &= MASK51;
        self.0[0] += c * 19;
        c = self.0[0] >> 51;
        self.0[0] &= MASK51;
        self.0[1] += c;
        self
    }

    fn to_bytes(self) -> [u8; 32] {
        let mut h = self.reduce().0;
        // Final canonical reduction mod p = 2^255 - 19
        let mut q = (h[0] + 19) >> 51;
        q = (h[1] + q) >> 51;
        q = (h[2] + q) >> 51;
        q = (h[3] + q) >> 51;
        q = (h[4] + q) >> 51;

        h[0] += 19 * q;
        let mut c = h[0] >> 51;
        h[0] &= MASK51;
        h[1] += c;
        c = h[1] >> 51;
        h[1] &= MASK51;
        h[2] += c;
        c = h[2] >> 51;
        h[2] &= MASK51;
        h[3] += c;
        c = h[3] >> 51;
        h[3] &= MASK51;
        h[4] += c;
        h[4] &= MASK51;

        let mut out = [0u8; 32];
        let w0 = h[0] | (h[1] << 51);
        let w1 = (h[1] >> 13) | (h[2] << 38);
        let w2 = (h[2] >> 26) | (h[3] << 25);
        let w3 = (h[3] >> 39) | (h[4] << 12);
        out[0..8].copy_from_slice(&w0.to_le_bytes());
        out[8..16].copy_from_slice(&w1.to_le_bytes());
        out[16..24].copy_from_slice(&w2.to_le_bytes());
        out[24..32].copy_from_slice(&w3.to_le_bytes());
        out
    }

    fn add(self, rhs: Fe) -> Fe {
        Fe([
            self.0[0] + rhs.0[0],
            self.0[1] + rhs.0[1],
            self.0[2] + rhs.0[2],
            self.0[3] + rhs.0[3],
            self.0[4] + rhs.0[4],
        ])
        .reduce()
    }

    fn sub(self, rhs: Fe) -> Fe {
        let a = self.reduce().0;
        let b = rhs.reduce().0;
        // Add 2*p to avoid underflow before subtracting b.
        Fe([
            (a[0] + 0x000f_ffff_ffff_ffda) - b[0],
            (a[1] + 0x000f_ffff_ffff_fffe) - b[1],
            (a[2] + 0x000f_ffff_ffff_fffe) - b[2],
            (a[3] + 0x000f_ffff_ffff_fffe) - b[3],
            (a[4] + 0x000f_ffff_ffff_fffe) - b[4],
        ])
        .reduce()
    }

    fn neg(self) -> Fe {
        Fe::ZERO.sub(self)
    }

    fn mul(self, rhs: Fe) -> Fe {
        let a = self.reduce().0;
        let b = rhs.reduce().0;
        let a0 = a[0] as u128;
        let a1 = a[1] as u128;
        let a2 = a[2] as u128;
        let a3 = a[3] as u128;
        let a4 = a[4] as u128;

        let b0 = b[0] as u128;
        let b1 = b[1] as u128;
        let b2 = b[2] as u128;
        let b3 = b[3] as u128;
        let b4 = b[4] as u128;

        let b1_19 = b1 * 19;
        let b2_19 = b2 * 19;
        let b3_19 = b3 * 19;
        let b4_19 = b4 * 19;

        let mut t0 = a0 * b0 + a1 * b4_19 + a2 * b3_19 + a3 * b2_19 + a4 * b1_19;
        let mut t1 = a0 * b1 + a1 * b0 + a2 * b4_19 + a3 * b3_19 + a4 * b2_19;
        let mut t2 = a0 * b2 + a1 * b1 + a2 * b0 + a3 * b4_19 + a4 * b3_19;
        let mut t3 = a0 * b3 + a1 * b2 + a2 * b1 + a3 * b0 + a4 * b4_19;
        let mut t4 = a0 * b4 + a1 * b3 + a2 * b2 + a3 * b1 + a4 * b0;

        let mask = MASK51 as u128;
        t1 += t0 >> 51;
        t0 &= mask;
        t2 += t1 >> 51;
        t1 &= mask;
        t3 += t2 >> 51;
        t2 &= mask;
        t4 += t3 >> 51;
        t3 &= mask;
        t0 += (t4 >> 51) * 19;
        t4 &= mask;
        t1 += t0 >> 51;
        t0 &= mask;

        Fe([t0 as u64, t1 as u64, t2 as u64, t3 as u64, t4 as u64])
    }

    fn sq(self) -> Fe {
        self.mul(self)
    }

    fn sq_n(mut self, n: usize) -> Fe {
        for _ in 0..n {
            self = self.sq();
        }
        self
    }

    /// Compute self^((p - 5) / 8) = self^(2^252 - 3).
    fn pow22523(self) -> Fe {
        let t0 = self.sq();
        let t1 = t0.sq_n(2);
        let t1 = self.mul(t1);
        let t0 = t0.mul(t1);
        let t0 = t0.sq();
        let t0 = t1.mul(t0);
        let t1 = t0.sq_n(5);
        let t0 = t1.mul(t0);
        let t1 = t0.sq_n(10);
        let t1 = t1.mul(t0);
        let t2 = t1.sq_n(20);
        let t1 = t2.mul(t1);
        let t1 = t1.sq_n(10);
        let t0 = t1.mul(t0);
        let t1 = t0.sq_n(50);
        let t1 = t1.mul(t0);
        let t2 = t1.sq_n(100);
        let t1 = t2.mul(t1);
        let t1 = t1.sq_n(50);
        let t0 = t1.mul(t0);
        let t0 = t0.sq_n(2);
        t0.mul(self)
    }

    fn is_zero(self) -> bool {
        self.to_bytes() == [0u8; 32]
    }

    fn is_negative(self) -> bool {
        (self.to_bytes()[0] & 1) == 1
    }
}

// ---------------------------------------------------------------------------
// Extended twisted Edwards curve point (X : Y : Z : T)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct ExtendedPoint {
    x: Fe,
    y: Fe,
    z: Fe,
    t: Fe,
}

impl ExtendedPoint {
    const IDENTITY: ExtendedPoint = ExtendedPoint {
        x: Fe::ZERO,
        y: Fe::ONE,
        z: Fe::ONE,
        t: Fe::ZERO,
    };

    fn basepoint() -> ExtendedPoint {
        // RFC 8032 §5.1 base point B
        let bx = Fe::from_bytes(&[
            0x1a, 0xd5, 0x25, 0x8f, 0x60, 0x2d, 0x56, 0xc9, 0xb2, 0xa7, 0x25, 0x95, 0x60, 0xc7,
            0x2c, 0x69, 0x5c, 0xdc, 0xd6, 0xfd, 0x31, 0xe2, 0xa4, 0xc0, 0xfe, 0x53, 0x6e, 0xcd,
            0xd3, 0x36, 0x69, 0x21,
        ]);
        let by = Fe::from_bytes(&[
            0x58, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66,
            0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66,
            0x66, 0x66, 0x66, 0x66,
        ]);
        ExtendedPoint {
            x: bx,
            y: by,
            z: Fe::ONE,
            t: bx.mul(by),
        }
    }

    fn decompress(bytes: &[u8; 32]) -> Option<ExtendedPoint> {
        let sign = (bytes[31] >> 7) & 1 == 1;
        let mut y_bytes = *bytes;
        y_bytes[31] &= 0x7f;

        // Verify y < p (RFC 8032 §5.1.3 requires canonical encoding).
        let y = Fe::from_bytes(&y_bytes);
        if y.to_bytes() != y_bytes {
            return None;
        }

        // u = y^2 - 1, v = d * y^2 + 1
        let y2 = y.sq();
        let u = y2.sub(Fe::ONE);
        let v = y2.mul(Fe::D).add(Fe::ONE);

        // Candidate x = u * v^3 * (u * v^7)^((p-5)/8)
        let v2 = v.sq();
        let v3 = v2.mul(v);
        let v7 = v3.sq().mul(v);
        let uv3 = u.mul(v3);
        let uv7 = u.mul(v7);
        let mut x = uv3.mul(uv7.pow22523());

        // Check v * x^2 == u or -u
        let vx2 = v.mul(x.sq());
        if !vx2.sub(u).is_zero() {
            if vx2.add(u).is_zero() {
                x = x.mul(Fe::SQRT_M1);
            } else {
                return None;
            }
        }

        if x.is_zero() && sign {
            return None;
        }
        if x.is_negative() != sign {
            x = x.neg();
        }

        Some(ExtendedPoint {
            x,
            y,
            z: Fe::ONE,
            t: x.mul(y),
        })
    }

    /// Unified extended point addition (RFC 8032 §5.1.4).
    fn add(&self, rhs: &ExtendedPoint) -> ExtendedPoint {
        let a = self.y.sub(self.x).mul(rhs.y.sub(rhs.x));
        let b = self.y.add(self.x).mul(rhs.y.add(rhs.x));
        let c = self.t.mul(Fe::D2).mul(rhs.t);
        let d = self.z.add(self.z).mul(rhs.z);
        let e = b.sub(a);
        let f = d.sub(c);
        let g = d.add(c);
        let h = b.add(a);
        ExtendedPoint {
            x: e.mul(f),
            y: g.mul(h),
            z: f.mul(g),
            t: e.mul(h),
        }
    }

    fn double(&self) -> ExtendedPoint {
        self.add(self)
    }

    fn scalar_mul(&self, scalar: &[u8; 32]) -> ExtendedPoint {
        let mut acc = ExtendedPoint::IDENTITY;
        let mut base = *self;
        for byte in scalar {
            for bit in 0..8 {
                if (byte >> bit) & 1 == 1 {
                    acc = acc.add(&base);
                }
                base = base.double();
            }
        }
        acc
    }

    fn equals(&self, rhs: &ExtendedPoint) -> bool {
        // X1*Z2 == X2*Z1 && Y1*Z2 == Y2*Z1
        self.x.mul(rhs.z).sub(rhs.x.mul(self.z)).is_zero()
            && self.y.mul(rhs.z).sub(rhs.y.mul(self.z)).is_zero()
    }
}

// ---------------------------------------------------------------------------
// Scalar arithmetic mod L = 2^252 + 27742317777372353535851937790883648493
// ---------------------------------------------------------------------------

const L_BYTES: [u8; 32] = [
    0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10,
];

fn scalar_is_canonical(s: &[u8; 32]) -> bool {
    for i in (0..32).rev() {
        if s[i] < L_BYTES[i] {
            return true;
        }
        if s[i] > L_BYTES[i] {
            return false;
        }
    }
    false // s == L is not canonical
}

/// Reduce a 512-bit little-endian integer modulo L using binary long division.
fn scalar_reduce_mod_l(input: &[u8; 64]) -> [u8; 32] {
    let mut rem = [0u8; 33]; // 264 bits (enough to hold 2*L without overflow)
    for bit_idx in (0..512).rev() {
        // rem = (rem << 1) | bit
        let mut carry = (input[bit_idx / 8] >> (bit_idx % 8)) & 1;
        for byte in &mut rem {
            let next_carry = *byte >> 7;
            *byte = (*byte << 1) | carry;
            carry = next_carry;
        }
        // If rem >= L, rem -= L
        if ge_l(&rem) {
            sub_l(&mut rem);
        }
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&rem[..32]);
    out
}

fn ge_l(rem: &[u8; 33]) -> bool {
    if rem[32] > 0 {
        return true;
    }
    for i in (0..32).rev() {
        if rem[i] > L_BYTES[i] {
            return true;
        }
        if rem[i] < L_BYTES[i] {
            return false;
        }
    }
    true
}

fn sub_l(rem: &mut [u8; 33]) {
    let mut borrow: u16 = 0;
    for i in 0..32 {
        let a = rem[i] as u16;
        let b = L_BYTES[i] as u16 + borrow;
        if a >= b {
            rem[i] = (a - b) as u8;
            borrow = 0;
        } else {
            rem[i] = (a + 256 - b) as u8;
            borrow = 1;
        }
    }
    rem[32] = rem[32].wrapping_sub(borrow as u8);
}

// ---------------------------------------------------------------------------
// Dependency-free SHA-512 (FIPS 180-4)
// ---------------------------------------------------------------------------

const SHA512_IV: [u64; 8] = [
    0x6a09e667f3bcc908,
    0xbb67ae8584caa73b,
    0x3c6ef372fe94f82b,
    0xa54ff53a5f1d36f1,
    0x510e527fade682d1,
    0x9b05688c2b3e6c1f,
    0x1f83d9abfb41bd6b,
    0x5be0cd19137e2179,
];

const SHA512_K: [u64; 80] = [
    0x428a2f98d728ae22,
    0x7137449123ef65cd,
    0xb5c0fbcfec4d3b2f,
    0xe9b5dba58189dbbc,
    0x3956c25bf348b538,
    0x59f111f1b605d019,
    0x923f82a4af194f9b,
    0xab1c5ed5da6d8118,
    0xd807aa98a3030242,
    0x12835b0145706fbe,
    0x243185be4ee4b28c,
    0x550c7dc3d5ffb4e2,
    0x72be5d74f27b896f,
    0x80deb1fe3b1696b1,
    0x9bdc06a725c71235,
    0xc19bf174cf692694,
    0xe49b69c19ef14ad2,
    0xefbe4786384f25e3,
    0x0fc19dc68b8cd5b5,
    0x240ca1cc77ac9c65,
    0x2de92c6f592b0275,
    0x4a7484aa6ea6e483,
    0x5cb0a9dcbd41fbd4,
    0x76f988da831153b5,
    0x983e5152ee66dfab,
    0xa831c66d2db43210,
    0xb00327c898fb213f,
    0xbf597fc7beef0ee4,
    0xc6e00bf33da88fc2,
    0xd5a79147930aa725,
    0x06ca6351e003826f,
    0x142929670a0e6e70,
    0x27b70a8546d22ffc,
    0x2e1b21385c26c926,
    0x4d2c6dfc5ac42aed,
    0x53380d139d95b3df,
    0x650a73548baf63de,
    0x766a0abb3c77b2a8,
    0x81c2c92e47edaee6,
    0x92722c851482353b,
    0xa2bfe8a14cf10364,
    0xa81a664bbc423001,
    0xc24b8b70d0f89791,
    0xc76c51a30654be30,
    0xd192e819d6ef5218,
    0xd69906245565a910,
    0xf40e35855771202a,
    0x106aa07032bbd1b8,
    0x19a4c116b8d2d0c8,
    0x1e376c085141ab53,
    0x2748774cdf8eeb99,
    0x34b0bcb5e19b48a8,
    0x391c0cb3c5c95a63,
    0x4ed8aa4ae3418acb,
    0x5b9cca4f7763e373,
    0x682e6ff3d6b2b8a3,
    0x748f82ee5defb2fc,
    0x78a5636f43172f60,
    0x84c87814a1f0ab72,
    0x8cc702081a6439ec,
    0x90befffa23631e28,
    0xa4506cebde82bde9,
    0xbef9a3f7b2c67915,
    0xc67178f2e372532b,
    0xca273eceea26619c,
    0xd186b8c721c0c207,
    0xeada7dd6cde0eb1e,
    0xf57d4f7fee6ed178,
    0x06f067aa72176fba,
    0x0a637dc5a2c898a6,
    0x113f9804bef90dae,
    0x1b710b35131c471b,
    0x28db77f523047d84,
    0x32caab7b40c72493,
    0x3c9ebe0a15c9bebc,
    0x431d67c49c100d4c,
    0x4cc5d4becb3e42b6,
    0x597f299cfc657e2a,
    0x5fcb6fab3ad6faec,
    0x6c44198c4a475817,
];

struct Sha512 {
    state: [u64; 8],
    buf: [u8; 128],
    buf_len: usize,
    total_len: u128,
}

impl Sha512 {
    fn new() -> Self {
        Self {
            state: SHA512_IV,
            buf: [0u8; 128],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len += data.len() as u128;
        if self.buf_len > 0 {
            let take = (128 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 128 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 128 {
            let mut block = [0u8; 128];
            block.copy_from_slice(&data[..128]);
            self.compress(&block);
            data = &data[128..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 64] {
        let bit_len = self.total_len * 8;
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > 112 {
            self.buf[self.buf_len..128].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf.fill(0);
            self.buf_len = 0;
        } else {
            self.buf[self.buf_len..112].fill(0);
        }
        self.buf[112..128].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = [0u8; 64];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 8..(i + 1) * 8].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; 128]) {
        let mut w = [0u64; 80];
        for i in 0..16 {
            w[i] = u64::from_be_bytes([
                block[i * 8],
                block[i * 8 + 1],
                block[i * 8 + 2],
                block[i * 8 + 3],
                block[i * 8 + 4],
                block[i * 8 + 5],
                block[i * 8 + 6],
                block[i * 8 + 7],
            ]);
        }
        for i in 16..80 {
            let s0 = w[i - 15].rotate_right(1) ^ w[i - 15].rotate_right(8) ^ (w[i - 15] >> 7);
            let s1 = w[i - 2].rotate_right(19) ^ w[i - 2].rotate_right(61) ^ (w[i - 2] >> 6);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..80 {
            let s1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA512_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

// ---------------------------------------------------------------------------
// Hex & Base64 helpers
// ---------------------------------------------------------------------------

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(TABLE[(b >> 4) as usize] as char);
        out.push(TABLE[(b & 0x0f) as usize] as char);
    }
    out
}

pub(crate) fn hex_decode(text: &str) -> Result<Vec<u8>, CryptoError> {
    let bytes = text.as_bytes();
    if bytes.len() % 2 != 0 {
        return Err(CryptoError::new("hex string must have even length"));
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, CryptoError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(CryptoError::new(format!(
            "invalid hex character '{}'",
            b as char
        ))),
    }
}

fn base64_decode(input: &str) -> Result<Vec<u8>, CryptoError> {
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.len() % 4 != 0 {
        return Err(CryptoError::new("invalid base64 length"));
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for chunk in bytes.chunks_exact(4) {
        let mut vals = [0u8; 4];
        let mut pad = 0usize;
        for (i, &c) in chunk.iter().enumerate() {
            if c == b'=' {
                pad += 1;
                vals[i] = 0;
            } else {
                vals[i] = b64_val(c)?;
            }
        }
        let n = ((vals[0] as u32) << 18)
            | ((vals[1] as u32) << 12)
            | ((vals[2] as u32) << 6)
            | (vals[3] as u32);
        out.push(((n >> 16) & 0xff) as u8);
        if pad < 2 {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if pad < 1 {
            out.push((n & 0xff) as u8);
        }
    }
    Ok(out)
}

fn b64_val(c: u8) -> Result<u8, CryptoError> {
    match c {
        b'A'..=b'Z' => Ok(c - b'A'),
        b'a'..=b'z' => Ok(c - b'a' + 26),
        b'0'..=b'9' => Ok(c - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(CryptoError::new(format!(
            "invalid base64 character '{}'",
            c as char
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc8032_test_vector_1_empty_message() {
        let pk =
            PublicKey::parse("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")
                .unwrap();
        let sig = Signature::parse(
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155\
             5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        )
        .unwrap();
        assert!(pk.verify(b"", &sig));
        assert!(!pk.verify(b"tampered", &sig));
    }

    #[test]
    fn rfc8032_test_vector_2_one_byte() {
        let pk =
            PublicKey::parse("3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c")
                .unwrap();
        let sig = Signature::parse(
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da\
             085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        )
        .unwrap();
        assert!(pk.verify(&[0x72], &sig));
        assert!(!pk.verify(&[0x73], &sig));
    }

    #[test]
    fn rfc8032_test_vector_3_two_bytes() {
        let pk =
            PublicKey::parse("fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025")
                .unwrap();
        let sig = Signature::parse(
            "6291d657deec24024827e69c3abe01a30ce548a284743a445e3680d7db5ac3ac\
             18ff9b538d16f290ae67f760984dc6594a7c15e9716ed28dc027beceea1ec40a",
        )
        .unwrap();
        assert!(pk.verify(&[0xaf, 0x82], &sig));
    }

    #[test]
    fn rejects_non_canonical_scalar() {
        let pk =
            PublicKey::parse("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")
                .unwrap();
        let mut sig = [0u8; 64];
        sig[32..].copy_from_slice(&L_BYTES); // S == L must be rejected
        assert!(!verify(&pk.0, b"", &sig));
    }

    #[test]
    fn parses_openssl_spki_pem() {
        // Construct an SPKI PEM for RFC 8032 vector 1 public key
        let mut der = Vec::from(ED25519_SPKI_PREFIX);
        der.extend_from_slice(
            &hex_decode("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a")
                .unwrap(),
        );
        // Base64 encode for test
        const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut b64 = String::new();
        for chunk in der.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = *chunk.get(1).unwrap_or(&0) as u32;
            let b2 = *chunk.get(2).unwrap_or(&0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;
            b64.push(B64[((n >> 18) & 63) as usize] as char);
            b64.push(B64[((n >> 12) & 63) as usize] as char);
            b64.push(if chunk.len() > 1 {
                B64[((n >> 6) & 63) as usize] as char
            } else {
                '='
            });
            b64.push(if chunk.len() > 2 {
                B64[(n & 63) as usize] as char
            } else {
                '='
            });
        }
        let pem = format!("-----BEGIN PUBLIC KEY-----\n{b64}\n-----END PUBLIC KEY-----\n");
        let parsed = PublicKey::parse(&pem).expect("parse pem");
        assert_eq!(
            parsed.to_hex(),
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
        );
    }
}
