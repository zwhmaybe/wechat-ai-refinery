use std::path::Path;
fn main() {
    let db = app_lib::diag::current_db_storage();
    let dec = app_lib::diag::current_dec_dir().to_string_lossy().to_string();
    let sid = "51708072779@chatroom";
    let kh = app_lib::config::load_media_key(&db).unwrap();
    let kb = hex::decode(&kh).unwrap();
    let mut key = [0u8; 16];
    key.copy_from_slice(&kb[..16]);
    let _ = key;

    // 图片
    let mut n_img = 0; let mut img_bytes = 0usize;
    for lid in 141i64..200 {
        if let Some((b, mime)) = app_lib::media::image_bytes_for_msg(Path::new(&db), Path::new(&dec), sid, lid) {
            println!("lid={lid} image {mime} {}B", b.len());
            n_img += 1; img_bytes += b.len();
            if n_img >= 3 { break; }
        }
    }
    println!("images ok: {n_img} total {img_bytes}B");

    // 文件正文
    let f = app_lib::media::find_file_by_name(Path::new(&db), "2026年运营改善活动复盘.xlsx");
    println!("file found: {:?}", f.is_some());
    if let Some(p) = f {
        let t = app_lib::media::preview_office_file(&p);
        println!("xlsx text: {:?} chars", t.map(|x| x.chars().count()));
    }

    // 链接抓取
    let t = app_lib::media::fetch_link_text("https://www.workbuddy.cn/", 500);
    println!("link fetch: {:?}", t.map(|x| format!("{} chars", x.chars().count())));

    // 视频抽帧
    if let Some(mp4) = app_lib::media::find_video_file(Path::new(&db), "294df85734a8dcb8aaeb0935272e15e5") {
        let fr = app_lib::media::extract_video_frame(&mp4);
        println!("video frame: {:?}", fr.map(|x| x.len()));
    } else {
        println!("video file not found");
    }
}
