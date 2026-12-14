//! Dump the decoded `djmd` fields of the first N samples of a clip (P2-T7 dev tool).
//! `cargo run -p dailies-ingest --example djmd_dump -- <clip.MP4> [N]`

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let path = std::path::PathBuf::from(args.next().expect("usage: djmd_dump <file> [n]"));
    let n: usize = args.next().and_then(|s| s.parse().ok()).unwrap_or(1);
    let track = dailies_ingest::mp4::find_track(&path, b"djmd")?.expect("no djmd track");
    println!(
        "track {} timescale {} samples {}",
        track.track_id,
        track.timescale,
        track.samples.len()
    );
    let mut f = std::fs::File::open(&path)?;
    for s in track.samples.iter().take(n) {
        let buf = dailies_ingest::mp4::read_sample(&mut f, s)?;
        println!("--- t={:.3} size={}", s.t, s.size);
        let m = dailies_ingest::protobuf::parse(&buf)?;
        if let Ok(paths) = std::env::var("DJMD_RAW") {
            for p in paths.split(',') {
                for v in m.get_all(p) {
                    if let dailies_ingest::protobuf::Value::Bytes(b, _) = v {
                        println!("RAW {p} = {:02x?}", b);
                    }
                }
            }
            continue;
        }
        for (p, v) in m.leaves() {
            use dailies_ingest::protobuf::Value;
            let shown = match v {
                Value::Varint(x) => format!("varint {x}"),
                Value::Fixed32(x) => format!("f32 {} (u32 {x})", f32::from_bits(*x)),
                Value::Fixed64(x) => format!("u64 {x}"),
                Value::Bytes(b, _) => match std::str::from_utf8(b) {
                    Ok(s) => format!("str {s:?}"),
                    Err(_) => format!("bytes {:02x?}", b),
                },
            };
            println!("{p} = {shown}");
        }
    }
    Ok(())
}
