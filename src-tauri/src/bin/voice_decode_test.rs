use std::path::{Path, PathBuf};
fn main() {
    let dec = app_lib::diag::current_dec_dir();
    // 取第一条语音做解码验证
    let sid = app_lib::diag::arg_or("sid", ""); // --sid=<会话id>
    match app_lib::media::find_voice_data(&dec, &sid, 4) {
        Some(d) => {
            println!("silk 提取 OK {}B head={}", d.len(), hex::encode(&d[..8.min(d.len())]));
            let cache = Path::new(r"D:\Code\wechat-ai-refinery\.tmp\voice_out");
            let p = app_lib::media::export_voice(&d, cache, "test_lwf");
            println!("export_voice -> {:?}", p);
            if let Some(ref path) = p {
                if path.extension().is_some_and(|e| e == "wav") {
                    println!("WAV 大小 {}", std::fs::metadata(path).map(|m| m.len()).unwrap_or(0));
                }
            }
        }
        None => println!("silk 提取失败"),
    }
}
