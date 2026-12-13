#![forbid(unsafe_code)]

fn field(name: &str) -> String {
    std::fs::read_to_string(format!("/case/{name}")).unwrap()
}

fn main() {
    for domain in ["bücher.example", "bu\u{308}cher.example"] {
        assert_eq!(idna::domain_to_ascii(domain).unwrap(), "xn--bcher-kva.example");
    }
    let target: f64 = field("target_ratio").parse().unwrap();
    let out = cjk046::preview(&field("content"), &field("context"), Some(target)).unwrap();
    assert_eq!(out.compressed.as_bytes(), field("compressed").as_bytes());
    assert_eq!(out.original_tokens, field("original_tokens").parse::<usize>().unwrap());
    assert_eq!(out.compressed_tokens, field("compressed_tokens").parse::<usize>().unwrap());
    assert_eq!(out.kept_segments, field("kept_segments").parse::<usize>().unwrap());
    assert_eq!(out.total_segments, field("total_segments").parse::<usize>().unwrap());
    let ratio: f64 = field("compression_ratio").parse().unwrap();
    assert_eq!(out.compression_ratio.to_bits(), ratio.to_bits());
    println!("PASS idna-nfc=2 fixture=unicode_d46b3fb761b1 fields=6");
}
