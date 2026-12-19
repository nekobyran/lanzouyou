//! Official Lanzou Premium AES-128-ECB and PKCS7 wire encoding.

use aes::{
    cipher::{Array, BlockCipherEncrypt, KeyInit},
    Aes128,
};

const AES_KEY: &[u8; 16] = b"lanZouY-disk-app";

pub fn aes128_ecb_encrypt_hex(data: &[u8], key: &[u8; 16]) -> String {
    let cipher = Aes128::new(&Array::from(*key));
    let padding = 16 - data.len() % 16;
    let mut padded = data.to_vec();
    padded.resize(data.len() + padding, padding as u8);
    let mut encoded = String::with_capacity(padded.len() * 2);
    for chunk in padded.chunks_exact(16) {
        let mut block = Array::from(<[u8; 16]>::try_from(chunk).unwrap());
        cipher.encrypt_block(&mut block);
        for byte in block {
            use std::fmt::Write;
            write!(&mut encoded, "{byte:02x}").unwrap();
        }
    }
    encoded
}

pub fn encrypt_web_timestamp(timestamp_ms: i64) -> String {
    aes128_ecb_encrypt_hex(timestamp_ms.to_string().as_bytes(), AES_KEY).to_ascii_uppercase()
}

pub fn encrypt_download_payload(payload: &str) -> String {
    aes128_ecb_encrypt_hex(payload.as_bytes(), AES_KEY).to_ascii_uppercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_aes128_nist_known_answer() {
        let key = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let plain = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        assert_eq!(
            &aes128_ecb_encrypt_hex(&plain, &key)[..32],
            "69c4e0d86a7b0430d8cdb78070b4c55a"
        );
    }

    #[test]
    fn test_encrypt_web_timestamp_format() {
        assert_eq!(
            encrypt_web_timestamp(1712345678901),
            "E3181746A78B259D735507FFEEB28C91"
        );
    }
}
