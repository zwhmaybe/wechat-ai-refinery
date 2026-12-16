fn main() {
    let app = app_lib::diag::current_dec_dir().to_string_lossy().to_string();
    let con = rusqlite::Connection::open(app).unwrap();
    let tab = "Msg_96175d7784c9c64bb84ad3a16f650a5b";
    let b: Vec<u8> = con.query_row(&format!("SELECT message_content FROM \"{tab}\" WHERE local_id=62"), [], |r| r.get(0)).unwrap();
    println!("len={} head={}", b.len(), hex::encode(&b[..8]));
    match zstd::stream::decode_all(&b[..]) {
        Ok(v) => println!("decode_all OK {} bytes: {}", v.len(), String::from_utf8_lossy(&v[..40.min(v.len())])),
        Err(e) => println!("decode_all ERR: {e}"),
    }
    let mut out = Vec::new();
    let mut cur = std::io::Cursor::new(&b);
    match zstd::stream::copy_decode(&mut cur, &mut out) {
        Ok(_) => println!("copy_decode OK out={}", out.len()),
        Err(e) => println!("copy_decode ERR: {e}"),
    }
}
