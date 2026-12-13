//! One render per process. No store, marker resolution, or alternate decoder.
use headroom_core::compaction::expand_compacted;
use std::io::{self, Read, Write};

const INPUT: usize = 64 * 1024;
const OUTPUT: usize = 4 * 1024 * 1024;
const PREFIX: &[u8] = b"{\"format\":\"headroom.csv-schema/0.46.0:1\",\"rows\":";

#[derive(Debug, PartialEq)]
enum Failure {
    Limit,
    Invalid,
}

// Bound serialization itself. Never publish a prefix of an oversized result.
struct Reply(Vec<u8>);

impl Write for Reply {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > OUTPUT - self.0.len() {
            return Err(io::Error::other("codec reply limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn reply(input: impl Read) -> Result<Vec<u8>, Failure> {
    let mut bytes = Vec::new();
    input
        .take(INPUT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Failure::Invalid)?;
    if bytes.len() > INPUT {
        return Err(Failure::Limit);
    }
    let text = std::str::from_utf8(&bytes).map_err(|_| Failure::Invalid)?;
    let rows = expand_compacted(text);
    let mut out = Reply(PREFIX.to_vec());
    // The workspace's ordered, arbitrary-precision Value must not pass through f64.
    serde_json::to_writer(&mut out, &rows).map_err(|e| {
        if e.is_io() {
            Failure::Limit
        } else {
            Failure::Invalid
        }
    })?;
    out.write_all(b"}\n").map_err(|_| Failure::Limit)?;
    Ok(out.0)
}

pub(crate) fn run() -> anyhow::Result<()> {
    let bytes = match reply(io::stdin().lock()) {
        Ok(bytes) => bytes,
        Err(Failure::Limit) => std::process::exit(3),
        Err(Failure::Invalid) => anyhow::bail!("invalid codec input or encoding"),
    };
    let mut stdout = io::stdout().lock();
    stdout.write_all(&bytes)?;
    stdout.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_wire_and_numeric_tokens() {
        let data = b"[1]{z:float,a:int,b:float}\n1e+400,18446744073709551616,-0.0\n";
        let json = br#"[{"z":1e+400,"a":18446744073709551616,"b":-0.0}]"#;
        for (input, rows) in [
            (data.as_slice(), json.as_slice()),
            (b"[0]{n:int}\n".as_slice(), b"[]".as_slice()),
            (b"[]".as_slice(), b"null".as_slice()),
            (b"[1]{n:int}\n1".as_slice(), b"null".as_slice()),
        ] {
            assert_eq!(reply(input).unwrap(), [PREFIX, rows, b"}\n"].concat());
        }
    }

    #[test]
    fn byte_limits_and_framing() {
        assert_eq!(reply(&[0xff][..]), Err(Failure::Invalid));
        assert!(reply(vec![b'x'; INPUT].as_slice()).is_ok());
        assert_eq!(reply(vec![b'x'; INPUT + 1].as_slice()), Err(Failure::Limit));
        let mut out = Reply(vec![0; OUTPUT - 2]);
        out.write_all(b"}\n").unwrap();
        assert!(out.write_all(b"x").is_err());
        assert_eq!(out.0.len(), OUTPUT);
    }
}
