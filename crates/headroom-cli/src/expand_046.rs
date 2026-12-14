//! One render per process. No store, marker resolution, or alternate decoder.
use headroom_core::compaction::{expand_compacted, factor_values};
use std::io::{self, Read, Write};

const INPUT: usize = 64 * 1024;
const OUTPUT: usize = 4 * 1024 * 1024;
const PREFIX: &[u8] = b"{\"format\":\"headroom.csv-schema/0.46.0:1\",\"rows\":";
const FACTOR_PREFIX: &[u8] = b"{\"format\":\"headroom.csv-schema.factor/0.46.0:1\",\"render\":";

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

fn read_render(input: impl Read) -> Result<String, Failure> {
    let mut bytes = Vec::new();
    input
        .take(INPUT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Failure::Invalid)?;
    if bytes.len() > INPUT {
        return Err(Failure::Limit);
    }
    String::from_utf8(bytes).map_err(|_| Failure::Invalid)
}

fn reply(input: impl Read) -> Result<Vec<u8>, Failure> {
    // The workspace's ordered, arbitrary-precision Value must not pass through f64.
    let rows = expand_compacted(&read_render(input)?);
    frame(PREFIX, |out| serde_json::to_writer(out, &rows))
}

fn factor_reply(input: impl Read) -> Result<Vec<u8>, Failure> {
    let text = read_render(input)?;
    // The core already requires a strict decode, smaller UTF-8 result and
    // verify::decodes_to against the original rows. No intermediate Python JSON.
    let render = factor_values(&text);
    frame(FACTOR_PREFIX, |out| serde_json::to_writer(out, &render))
}

fn frame(
    prefix: &[u8],
    encode: impl FnOnce(&mut Reply) -> serde_json::Result<()>,
) -> Result<Vec<u8>, Failure> {
    let mut out = Reply(prefix.to_vec());
    encode(&mut out).map_err(|e| {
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
    send(reply(io::stdin().lock()))
}

pub(crate) fn factor() -> anyhow::Result<()> {
    send(factor_reply(io::stdin().lock()))
}

fn send(result: Result<Vec<u8>, Failure>) -> anyhow::Result<()> {
    let bytes = match result {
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

    fn factored(text: &str) -> String {
        let bytes = factor_reply(text.as_bytes()).unwrap();
        let field = bytes.strip_prefix(FACTOR_PREFIX).unwrap();
        let body = field.strip_suffix(b"}\n").unwrap();
        serde_json::from_slice(body).unwrap()
    }

    #[test]
    fn factor_preserves_rejected_tied_and_larger_inputs() {
        for text in ["", "prose\r\n", "[1]{a:int}\n1", "[0]{a:int}\n", "<<ccr:"] {
            assert_eq!(factored(text), text);
        }
        for n in [11, 19, 20] {
            let x = "x".repeat(n);
            let text = format!("[2]{{k:string}}\n{x}\n{x}\n");
            let quoted = serde_json::to_string(&text).unwrap();
            assert_eq!(factored(&quoted), quoted);
            if n < 20 {
                assert_eq!(factored(&text), text);
            } else {
                let result = factored(&text);
                assert_eq!(result, format!("[2]{{k:string}} __dict:1\n@k=[\"{x}\"]\n0\n0\n"));
                assert_eq!(result.len() + 1, text.len());
                assert_eq!(factored(&result), result);
            }
        }
        assert_eq!(factor_reply(&[0xff][..]), Err(Failure::Invalid));
        assert_eq!(factor_reply(vec![0; INPUT + 1].as_slice()), Err(Failure::Limit));
    }

    #[test]
    fn factor_keeps_order_and_number_tokens() {
        use headroom_core::compaction::verify;
        let v = "x".repeat(40);
        let text = format!(
            "[2]{{z:string,a:float,n:int}}\n{v},-0.0,18446744073709551616\n{v},1e+400,1\n"
        );
        let decoded = expand_compacted(&text).unwrap();
        let compact = factored(&text);
        assert!(compact.len() < text.len());
        assert!(verify::decodes_to(&compact, &decoded));
        for changed in [
            compact.replace("-0.0", "0.0"),
            compact.replace(",1\n", ",1.0\n"),
            compact.replace("n:int", "n:string"),
        ] {
            assert!(expand_compacted(&changed).is_some());
            assert!(!verify::decodes_to(&changed, &decoded));
        }
        let reordered = format!(
            "[2]{{a:float,z:string,n:int}} __dict:1\n@z=[\"{v}\"]\n-0.0,0,18446744073709551616\n1e+400,0,1\n"
        );
        assert!(expand_compacted(&reordered).is_some());
        assert!(!verify::decodes_to(&reordered, &decoded));
    }
}
