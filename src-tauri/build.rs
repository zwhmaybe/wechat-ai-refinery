fn main() {
    // 构建时间戳（unix 秒），启动日志里输出，用于确认跑的是哪一版
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    println!("cargo:rustc-env=BUILD_TS={ts}");
    // MinGW(gnu) 下 Tauri 的 WebView2Loader 静态库引用了 MSVC CRT 的符号，
    // 这里编译一个 C stub 补齐，否则链接报 undefined reference。
    #[cfg(all(windows, target_env = "gnu"))]
    {
        let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap_or_default());
        let src = out_dir.join("msvc_crt_stub.c");
        let obj = out_dir.join("msvc_crt_stub.o");
        let lib = out_dir.join("libmsvc_crt_stub.a");

        // 要点：
        // 1) __security_cookie / _Init_thread_epoch 是**变量**，不能定义成函数
        // 2) std::nothrow / operator new / operator delete 是 MSVC 修饰名（含 ? @ 等字符），
        //    用 GNU as 的 .globl + .set 做别名指向本文件的 C 实现
        let code = r#"
#include <stdlib.h>

/* ---------- 栈保护 ---------- */
unsigned long long __security_cookie = 0x00002B992DDFA232ULL;
void __security_check_cookie(unsigned long long cookie) { (void)cookie; }
void __security_init_cookie(void) {}

/* ---------- C++ 局部静态线程初始化 ---------- */
int _Init_thread_epoch = 0;
void _Init_thread_header(int *p) { (void)p; }
void _Init_thread_footer(int *p) { (void)p; }

/* ---------- 其他 MSVC CRT 钩子（__dyn_tls_init 由 MinGW tlssup 提供，不要重复定义）---------- */
int _CRT_MT = 0;

/* ---------- C++ operator new/delete (nothrow) 的 C 实现 ---------- */
char __msvc_std_nothrow[16] = {0};
void *__msvc_new_nothrow(unsigned long long sz, const void *nt) {
    (void)nt;
    if (sz == 0) sz = 1;
    return calloc(1, (size_t)sz);
}
void __msvc_delete_sized(void *p, unsigned long long sz) {
    (void)sz;
    free(p);
}
void *__msvc_new_arr(unsigned long long sz) {
    if (sz == 0) sz = 1;
    return calloc(1, (size_t)sz);
}
void __msvc_delete_arr(void *p) { free(p); }

/* MSVC 名字修饰别名 */
__asm__(
    ".globl \"?nothrow@std@@3Unothrow_t@1@B\"\n"
    ".set \"?nothrow@std@@3Unothrow_t@1@B\", __msvc_std_nothrow\n"
    ".globl \"??2@YAPEAX_KAEBUnothrow_t@std@@@Z\"\n"
    ".set \"??2@YAPEAX_KAEBUnothrow_t@std@@@Z\", __msvc_new_nothrow\n"
    ".globl \"??3@YAXPEAX_K@Z\"\n"
    ".set \"??3@YAXPEAX_K@Z\", __msvc_delete_sized\n"
    ".globl \"??_U@YAPEAX_K@Z\"\n"
    ".set \"??_U@YAPEAX_K@Z\", __msvc_new_arr\n"
    ".globl \"??_V@YAXPEAX@Z\"\n"
    ".set \"??_V@YAXPEAX@Z\", __msvc_delete_arr\n"
);
"#;

        if std::fs::write(&src, code).is_ok() {
            let cc = std::env::var("CC").unwrap_or_else(|_| "gcc".into());
            let ok = std::process::Command::new(&cc)
                .args([
                    "-c",
                    "-O2",
                    src.to_string_lossy().as_ref(),
                    "-o",
                    obj.to_string_lossy().as_ref(),
                ])
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if ok {
                let ar = std::env::var("AR").unwrap_or_else(|_| "ar".into());
                let ok2 = std::process::Command::new(&ar)
                    .args([
                        "rcs",
                        lib.to_string_lossy().as_ref(),
                        obj.to_string_lossy().as_ref(),
                    ])
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                if ok2 {
                    println!("cargo:rustc-link-search=native={}", out_dir.display());
                    println!("cargo:rustc-link-lib=static:+whole-archive=msvc_crt_stub");
                }
            }
        }
    }
    tauri_build::build()
}
