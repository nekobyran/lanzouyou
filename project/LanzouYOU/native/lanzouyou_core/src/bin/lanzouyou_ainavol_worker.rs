use std::io::{self, Read, Write};

const MAGIC: u32 = 0x4156_4E50;
const ABI: u16 = 1;
const HEADER_SIZE: usize = 44;
const MOUNT: u16 = 1;
const DISPOSE: u16 = 2;
const HEALTH: u16 = 3;
const HEARTBEAT: u16 = 4;
const STATE_EXPORT: u16 = 5;
const STATE_IMPORT: u16 = 6;
const SERVICE_CALL: u16 = 12;
const ACK: u16 = 80;
const ERROR: u16 = 81;
const MAX_PAYLOAD: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy)]
struct Header {
    request_id: u64,
    message_type: u16,
}

fn main() {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    loop {
        let mut raw = [0_u8; HEADER_SIZE];
        match input.read_exact(&mut raw) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return,
            Err(_) => std::process::exit(65),
        }
        let header = match parse_header(&raw) {
            Ok(value) => value,
            Err(_) => std::process::exit(64),
        };
        let payload_size = u32::from_le_bytes(raw[36..40].try_into().unwrap()) as usize;
        if payload_size > MAX_PAYLOAD {
            if reply(&mut output, header, ERROR, b"payload too large").is_err() {
                std::process::exit(66);
            }
            continue;
        }
        let mut payload = vec![0_u8; payload_size];
        if input.read_exact(&mut payload).is_err() {
            std::process::exit(65);
        }
        let result = match header.message_type {
            MOUNT | HEALTH | HEARTBEAT => (ACK, b"healthy".to_vec()),
            STATE_EXPORT => (ACK, b"stateless".to_vec()),
            STATE_IMPORT => (ACK, Vec::new()),
            SERVICE_CALL => match std::str::from_utf8(&payload) {
                Ok(request) => (
                    ACK,
                    lanzouyou_core::parser_dispatch_json(request).into_bytes(),
                ),
                Err(_) => (ERROR, b"service payload must be UTF-8 JSON".to_vec()),
            },
            DISPOSE => {
                if reply(&mut output, header, ACK, &[]).is_err() {
                    std::process::exit(66);
                }
                return;
            }
            _ => (ERROR, b"unsupported request".to_vec()),
        };
        if reply(&mut output, header, result.0, &result.1).is_err() {
            std::process::exit(66);
        }
    }
}

fn parse_header(raw: &[u8; HEADER_SIZE]) -> Result<Header, ()> {
    if u32::from_le_bytes(raw[0..4].try_into().unwrap()) != MAGIC
        || u16::from_le_bytes(raw[4..6].try_into().unwrap()) != ABI
    {
        return Err(());
    }
    Ok(Header {
        message_type: u16::from_le_bytes(raw[8..10].try_into().unwrap()),
        request_id: u64::from_le_bytes(raw[12..20].try_into().unwrap()),
    })
}

fn reply(
    output: &mut impl Write,
    request: Header,
    message_type: u16,
    payload: &[u8],
) -> io::Result<()> {
    let size = u32::try_from(payload.len()).map_err(|_| io::Error::other("response too large"))?;
    let mut raw = [0_u8; HEADER_SIZE];
    raw[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    raw[4..6].copy_from_slice(&ABI.to_le_bytes());
    raw[8..10].copy_from_slice(&message_type.to_le_bytes());
    raw[12..20].copy_from_slice(&request.request_id.to_le_bytes());
    raw[36..40].copy_from_slice(&size.to_le_bytes());
    output.write_all(&raw)?;
    output.write_all(payload)?;
    output.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_official_packed_header() {
        let mut raw = [0_u8; HEADER_SIZE];
        raw[0..4].copy_from_slice(&MAGIC.to_le_bytes());
        raw[4..6].copy_from_slice(&ABI.to_le_bytes());
        raw[8..10].copy_from_slice(&SERVICE_CALL.to_le_bytes());
        raw[12..20].copy_from_slice(&42_u64.to_le_bytes());
        let header = parse_header(&raw).unwrap();
        assert_eq!(header.message_type, SERVICE_CALL);
        assert_eq!(header.request_id, 42);
    }

    #[test]
    fn rejects_wrong_magic_or_abi() {
        let raw = [0_u8; HEADER_SIZE];
        assert!(parse_header(&raw).is_err());
    }
}
