use std::io::{Read, Write};

use aes::cipher::{BlockEncrypt, KeyInit};
use crypto_bigint::{
    BoxedUint,
    modular::{BoxedMontyForm, BoxedMontyParams},
};
use md5::{Digest, Md5};
use zeroize::{Zeroize, Zeroizing};

use crate::error::{Error, ErrorKind, Result};

/// Authentication method chosen for a Standard RFB connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthMode {
    /// RFB security type 1 (None) — requires explicit user consent.
    None,
    /// RFB security type 2 (classic VNC DES challenge-response, max 8 bytes).
    VncPassword,
    /// Apple ARD security type 30 (DH + AES-128 username/password).
    MacLogin,
}

impl AuthMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "No authentication",
            Self::VncPassword => "VNC password",
            Self::MacLogin => "Mac account",
        }
    }
}

/// Ephemeral credentials kept in zeroized memory and never persisted or logged.
#[derive(Clone)]
pub struct Credentials {
    username: Zeroizing<String>,
    password: Zeroizing<String>,
}

impl Credentials {
    pub fn new(username: String, password: String) -> Self {
        Self {
            username: Zeroizing::new(username),
            password: Zeroizing::new(password),
        }
    }

    pub fn empty() -> Self {
        Self::new(String::new(), String::new())
    }

    pub fn username(&self) -> &str {
        &self.username
    }

    pub fn password(&self) -> &str {
        &self.password
    }

    pub fn validate(&self, mode: AuthMode) -> Result<()> {
        if self.username.contains('\0') || self.password.contains('\0') {
            return Err(Error::with_detail(
                ErrorKind::LoginFailed,
                "Credentials cannot contain NUL characters",
            ));
        }
        match mode {
            AuthMode::None => Ok(()),
            AuthMode::MacLogin => {
                if self.username.is_empty()
                    || self.password.is_empty()
                    || self.username.len() >= 64
                    || self.password.len() >= 64
                {
                    Err(Error::with_detail(
                        ErrorKind::LoginFailed,
                        "Mac login requires a username and password under 64 UTF-8 bytes",
                    ))
                } else {
                    Ok(())
                }
            }
            AuthMode::VncPassword => {
                if self.password.is_empty() || self.password.len() > 8 {
                    Err(Error::with_detail(
                        ErrorKind::LoginFailed,
                        "VNC password must be 1 to 8 bytes",
                    ))
                } else {
                    Ok(())
                }
            }
        }
    }
}

/// Apple ARD (security type 30) Diffie-Hellman + AES-128 account authentication.
/// Adapted from MacCanvas (AGPL-3.0-or-later).
pub fn mac_login(stream: &mut (impl Read + Write), credentials: &Credentials) -> Result<()> {
    credentials.validate(AuthMode::MacLogin)?;
    let mut header = [0; 4];
    stream.read_exact(&mut header)?;
    let generator = u16::from_be_bytes([header[0], header[1]]);
    let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
    if !(128..=1024).contains(&length) || generator < 2 {
        return Err(Error::with_detail(
            ErrorKind::Protocol,
            "Unsupported Apple DH key length or generator",
        ));
    }
    let mut modulus_bytes = vec![0; length];
    let mut peer_bytes = vec![0; length];
    stream.read_exact(&mut modulus_bytes)?;
    stream.read_exact(&mut peer_bytes)?;
    let first = modulus_bytes
        .iter()
        .position(|&byte| byte != 0)
        .ok_or_else(|| Error::with_detail(ErrorKind::Protocol, "Invalid DH modulus"))?;
    let modulus_bits = (length - first) * 8 - modulus_bytes[first].leading_zeros() as usize;
    if modulus_bits < 1024 || modulus_bytes[length - 1] & 1 == 0 {
        return Err(Error::with_detail(
            ErrorKind::Protocol,
            "Weak or invalid DH modulus",
        ));
    }
    let precision = (length * 8) as u32;
    let decode = |bytes: &[u8]| {
        BoxedUint::from_be_slice(bytes, precision)
            .map_err(|_| Error::with_detail(ErrorKind::Protocol, "Invalid DH integer"))
    };
    let modulus = decode(&modulus_bytes)?;
    let peer = decode(&peer_bytes)?;
    let one = BoxedUint::one_with_precision(precision);
    let maximum = modulus.wrapping_sub(&one);
    let generator = decode(&generator.to_be_bytes())?;
    if peer <= one || peer >= maximum || generator >= maximum {
        return Err(Error::with_detail(
            ErrorKind::Protocol,
            "Invalid DH public key",
        ));
    }
    let odd = modulus
        .into_odd()
        .into_option()
        .ok_or_else(|| Error::with_detail(ErrorKind::Protocol, "Invalid DH modulus"))?;
    let parameters = BoxedMontyParams::new_vartime(odd);
    let mut random = Zeroizing::new(vec![0; length]);
    getrandom::fill(&mut random)
        .map_err(|_| Error::with_detail(ErrorKind::LoginFailed, "CSPRNG failure"))?;
    if random.iter().all(|&byte| byte == 0) {
        return Err(Error::with_detail(
            ErrorKind::LoginFailed,
            "Invalid DH exponent",
        ));
    }
    let exponent = Zeroizing::new(decode(&random)?);
    let shared = Zeroizing::new(BoxedMontyForm::new(peer, &parameters).pow(&exponent));
    let shared_integer = Zeroizing::new(shared.retrieve());
    let shared_bytes = Zeroizing::new(shared_integer.to_be_bytes());
    let mut digest = Md5::digest(&shared_bytes[shared_bytes.len() - length..]);
    let mut key = Zeroizing::new([0u8; 16]);
    key.copy_from_slice(&digest);
    digest.as_mut_slice().zeroize();

    let mut packet = Zeroizing::new([0u8; 128]);
    getrandom::fill(&mut *packet)
        .map_err(|_| Error::with_detail(ErrorKind::LoginFailed, "CSPRNG failure"))?;
    packet[..credentials.username.len()].copy_from_slice(credentials.username.as_bytes());
    packet[credentials.username.len()] = 0;
    packet[64..64 + credentials.password.len()].copy_from_slice(credentials.password.as_bytes());
    packet[64 + credentials.password.len()] = 0;

    // Apple ARD mandates AES-128-ECB over this 128-byte block.
    let cipher = aes::Aes128::new_from_slice(&key[..])
        .map_err(|_| Error::with_detail(ErrorKind::LoginFailed, "Invalid auth key"))?;
    for block in packet.as_chunks_mut::<16>().0 {
        cipher.encrypt_block(block.into());
    }
    let public = BoxedMontyForm::new(generator, &parameters)
        .pow(&exponent)
        .retrieve()
        .to_be_bytes();
    stream.write_all(&packet[..])?;
    stream.write_all(&public[public.len() - length..])?;
    stream.flush()?;
    Ok(())
}

/// Classic VNC (security type 2) DES challenge-response authentication.
pub fn vnc_password(stream: &mut (impl Read + Write), credentials: &Credentials) -> Result<()> {
    credentials.validate(AuthMode::VncPassword)?;
    let mut key = Zeroizing::new([0u8; 8]);
    for (destination, &byte) in key.iter_mut().zip(credentials.password.as_bytes()) {
        *destination = byte.reverse_bits();
    }
    let mut challenge = Zeroizing::new([0u8; 16]);
    stream.read_exact(&mut *challenge)?;
    let cipher = des::Des::new_from_slice(&key[..])
        .map_err(|_| Error::with_detail(ErrorKind::LoginFailed, "Invalid VNC key"))?;
    for block in challenge.as_chunks_mut::<8>().0 {
        cipher.encrypt_block(block.into());
    }
    stream.write_all(&challenge[..])?;
    stream.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_credentials_strictly() {
        assert!(Credentials::new("user".into(), "p".repeat(64))
            .validate(AuthMode::MacLogin)
            .is_err());
        assert!(Credentials::new("".into(), "secret".into())
            .validate(AuthMode::MacLogin)
            .is_err());
        assert!(Credentials::new("user".into(), "secret".into())
            .validate(AuthMode::MacLogin)
            .is_ok());
        assert!(Credentials::new("".into(), "123456789".into())
            .validate(AuthMode::VncPassword)
            .is_err());
        assert!(Credentials::new("".into(), "secret".into())
            .validate(AuthMode::VncPassword)
            .is_ok());
    }
}
