// Hook 抓取通道：定位 Weixin.dll 里的 SQLCipher 密钥设置函数，在目标进程内
// 写入一段跳转 + 记录指令，把 sqlite3_key/key_v2/codec_attach 收到的明文 key
// 复制到目标进程内的环形缓冲区，主程序轮询读取并逐个用库的 salt/HMAC 验证。
//
// 不依赖固定版本号偏移：按特征码在 Weixin.dll 里现场定位函数入口。已实测
// 4.2.1.53：
//   sqlite3CodecAttach  rva 0x5be8fd0  (db, iDb, pKey, nKey)
//   sqlite3_key_v2      rva 0x5be9270  (db, zDb, pKey, nKey)
// 两个函数都从 r8 取 pKey、r9d 取 nKey，因此同一条 shellcode 对两者都适用。
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::wechat::DbSig;

// ---------------- Windows API ----------------

type Handle = *mut c_void;

#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
    fn CloseHandle(h: Handle) -> i32;
    fn ReadProcessMemory(
        h: Handle,
        base: *const c_void,
        buf: *mut c_void,
        size: usize,
        read: *mut usize,
    ) -> i32;
    fn WriteProcessMemory(
        h: Handle,
        base: *mut c_void,
        buf: *const c_void,
        size: usize,
        written: *mut usize,
    ) -> i32;
    fn VirtualAllocEx(
        h: Handle,
        addr: *mut c_void,
        size: usize,
        alloc_type: u32,
        protect: u32,
    ) -> *mut c_void;
    fn VirtualFreeEx(h: Handle, addr: *mut c_void, size: usize, free_type: u32) -> i32;
    fn VirtualProtectEx(
        h: Handle,
        addr: *mut c_void,
        size: usize,
        new_protect: u32,
        old_protect: *mut u32,
    ) -> i32;
}

#[repr(C)]
struct ModuleInfo {
    base: *mut c_void,
    size: u32,
    entry: *mut c_void,
}

#[link(name = "psapi")]
extern "system" {
    fn EnumProcessModules(
        h: Handle,
        modules: *mut *mut c_void,
        cb: u32,
        needed: *mut u32,
    ) -> i32;
    fn GetModuleFileNameExW(h: Handle, module: *mut c_void, name: *mut u16, size: u32) -> u32;
    fn GetModuleInformation(
        h: Handle,
        module: *mut c_void,
        info: *mut ModuleInfo,
        cb: u32,
    ) -> i32;
}

const ACCESS_READ: u32 = 0x0400 | 0x0010;
const ACCESS_RW: u32 = 0x0400 | 0x0010 | 0x0020 | 0x0008;
const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_RELEASE: u32 = 0x8000;
const PAGE_EXECUTE_READWRITE: u32 = 0x40;

// ---------------- 特征码 ----------------

struct HookSig {
    name: &'static str,
    /// 十六进制字节串，`??` 为通配（RIP 相对位移 / 跳转位移）
    pattern: &'static str,
    /// 被跳转覆盖的原始字节数，必须落在完整指令边界上
    prologue_len: usize,
}

const HOOK_SIGS: &[HookSig] = &[
    // sqlite3CodecAttach: 所有 sqlite3_key / sqlite3_key_v2 / rekey / PRAGMA key 的汇聚点
    // 参数：rcx=db, edx=iDb, r8=pKey, r9d=nKey
    HookSig {
        name: "sqlite3CodecAttach",
        pattern: "415741564154565755534883EC404889CE488B05????????4831E048894424384585C90F94C14D85C0410F94C231C04108CA0F85????",
        prologue_len: 17,
    },
    // 回退：sqlite3_key_v2 参数 rcx=db, rdx=zDb, r8=pKey, r9d=nKey
    HookSig {
        name: "sqlite3_key_v2",
        pattern: "415741564154565755534883EC204889D64885C90F94C04D85C00F94C208C24585C90F94C008D07563",
        prologue_len: 17,
    },
];

fn parse_pattern(s: &str) -> Vec<Option<u8>> {
    let hex: Vec<char> = s.chars().filter(|c| !c.is_whitespace()).collect();
    let mut out = Vec::with_capacity(hex.len() / 2);
    let mut i = 0;
    while i + 1 < hex.len() {
        let pair: String = [hex[i], hex[i + 1]].iter().collect();
        if pair == "??" {
            out.push(None);
        } else if let Ok(b) = u8::from_str_radix(&pair, 16) {
            out.push(Some(b));
        } else {
            return Vec::new();
        }
        i += 2;
    }
    out
}

fn match_at(buf: &[u8], off: usize, pat: &[Option<u8>]) -> bool {
    if off + pat.len() > buf.len() {
        return false;
    }
    for (i, p) in pat.iter().enumerate() {
        if let Some(b) = p {
            if buf[off + i] != *b {
                return false;
            }
        }
    }
    true
}

/// 在文件里按特征码查找，返回首次命中的 RVA。
fn find_pattern_in_file(path: &Path, pat: &[Option<u8>]) -> Result<Option<usize>, String> {
    use std::io::Read;
    if pat.is_empty() || pat.len() < 8 {
        return Err("特征码无效".into());
    }
    let first_fixed = pat.iter().position(|p| p.is_some()).unwrap_or(0);
    let first_byte = pat[first_fixed].unwrap();
    let mut f = std::fs::File::open(path).map_err(|e| format!("打开 {} 失败: {e}", path.display()))?;
    let mut pos: usize = 0;
    let mut carry: Vec<u8> = Vec::new();
    let chunk_sz = 8 * 1024 * 1024usize;
    let overlap = pat.len() - 1;
    loop {
        let mut buf = vec![0u8; chunk_sz];
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        buf.truncate(n);
        let mut data = Vec::with_capacity(carry.len() + n);
        let carry_len = carry.len();
        data.extend_from_slice(&carry);
        data.extend_from_slice(&buf);
        let mut i = 0usize;
        let limit = data.len().saturating_sub(pat.len() - 1);
        while i < limit {
            if data[i + first_fixed] == first_byte && match_at(&data, i, pat) {
                let abs = pos.saturating_sub(carry_len) + i;
                return Ok(Some(abs));
            }
            i += 1;
        }
        // 保留尾部 overlap 字节到下一块
        let keep_from = data.len().saturating_sub(overlap);
        carry = data[keep_from..].to_vec();
        pos += n;
    }
    Ok(None)
}

// ---------------- 模块定位 ----------------

fn find_module(pid: u32, name_lower: &str) -> Result<(usize, PathBuf), String> {
    unsafe {
        let h = OpenProcess(ACCESS_READ, 0, pid);
        if h.is_null() {
            return Err(format!("OpenProcess({pid}) 失败（需要管理员权限）"));
        }
        let mut mods = vec![std::ptr::null_mut::<c_void>(); 1024];
        let mut needed = 0u32;
        let ok = EnumProcessModules(
            h,
            mods.as_mut_ptr(),
            (mods.len() * std::mem::size_of::<*mut c_void>()) as u32,
            &mut needed,
        );
        if ok == 0 {
            CloseHandle(h);
            return Err("EnumProcessModules 失败".into());
        }
        let n = (needed as usize / std::mem::size_of::<*mut c_void>()).min(mods.len());
        let mut result = None;
        for m in mods.iter().take(n) {
            let mut buf = [0u16; 1024];
            let len = GetModuleFileNameExW(h, *m, buf.as_mut_ptr(), buf.len() as u32);
            if len == 0 {
                continue;
            }
            let path = String::from_utf16_lossy(&buf[..len as usize]);
            if path.to_lowercase().ends_with(name_lower) {
                let mut info = ModuleInfo {
                    base: std::ptr::null_mut(),
                    size: 0,
                    entry: std::ptr::null_mut(),
                };
                let iok = GetModuleInformation(
                    h,
                    *m,
                    &mut info,
                    std::mem::size_of::<ModuleInfo>() as u32,
                );
                if iok != 0 && !info.base.is_null() {
                    result = Some((info.base as usize, PathBuf::from(path)));
                }
                break;
            }
        }
        CloseHandle(h);
        result.ok_or_else(|| "未找到 Weixin.dll 模块".into())
    }
}

struct Located {
    module_base: usize,
    module_path: PathBuf,
    sig_name: &'static str,
    rva: usize,
    prologue_len: usize,
}

/// 读取 PE 节表：(VirtualAddress, PointerToRawData, SizeOfRawData)
fn read_pe_sections(path: &Path) -> Result<Vec<(u32, u32, u32)>, String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).map_err(|e| format!("打开 {} 失败: {e}", path.display()))?;
    let mut head = vec![0u8; 64 * 1024];
    let n = f.read(&mut head).map_err(|e| e.to_string())?;
    head.truncate(n);
    if head.len() < 0x40 || &head[..2] != b"MZ" {
        return Err("不是有效的 PE 文件".into());
    }
    let lfanew = u32::from_le_bytes(head[0x3c..0x40].try_into().unwrap()) as usize;
    if lfanew + 24 > head.len() || &head[lfanew..lfanew + 4] != b"PE\0\0" {
        return Err("PE 头损坏".into());
    }
    let nsec = u16::from_le_bytes(head[lfanew + 6..lfanew + 8].try_into().unwrap()) as usize;
    // COFF header（从 lfanew+4 开始）的 SizeOfOptionalHeader 在偏移 16
    let opt_sz = u16::from_le_bytes(head[lfanew + 20..lfanew + 22].try_into().unwrap()) as usize;
    let sec_off = lfanew + 24 + opt_sz;
    if sec_off + nsec * 40 > head.len() {
        return Err("PE 节表越界".into());
    }
    let mut out = Vec::with_capacity(nsec);
    for i in 0..nsec {
        let o = sec_off + i * 40;
        let va = u32::from_le_bytes(head[o + 12..o + 16].try_into().unwrap());
        let raw_sz = u32::from_le_bytes(head[o + 16..o + 20].try_into().unwrap());
        let raw_off = u32::from_le_bytes(head[o + 20..o + 24].try_into().unwrap());
        out.push((va, raw_off, raw_sz));
    }
    Ok(out)
}

fn file_offset_to_rva(sections: &[(u32, u32, u32)], off: usize) -> Option<u32> {
    for &(va, raw_off, raw_sz) in sections {
        let start = raw_off as usize;
        let end = start.saturating_add(raw_sz as usize);
        if off >= start && off < end {
            return Some(va + (off - start) as u32);
        }
    }
    None
}

fn locate_key_function(pid: u32) -> Result<Located, String> {
    locate_key_function_named(pid, None)
}

fn locate_key_function_named(pid: u32, want: Option<&str>) -> Result<Located, String> {
    let (module_base, module_path) = find_module(pid, "weixin.dll")?;
    let (sig_name, rva, prologue_len) = scan_dll_cached_named(&module_path, want)?;
    log::info!(
        "hook: {} 使用特征 {} @ rva=0x{rva:x}，模块基址=0x{module_base:x}",
        module_path.display(),
        sig_name
    );
    Ok(Located {
        module_base,
        module_path,
        sig_name,
        rva,
        prologue_len,
    })
}

/// 已扫描过的 DLL 路径 → (特征名, RVA, 覆盖长度)，避免每个 Weixin 进程重复扫 200MB 文件
static SIG_CACHE: std::sync::Mutex<Vec<(String, &'static str, usize, usize)>> =
    std::sync::Mutex::new(Vec::new());

fn scan_dll_cached_named(path: &Path, want: Option<&str>) -> Result<(&'static str, usize, usize), String> {
    let key = path.to_string_lossy().to_lowercase();
    if want.is_none() {
        if let Some((_, name, rva, plen)) = SIG_CACHE
            .lock()
            .unwrap()
            .iter()
            .find(|(p, _, _, _)| *p == key)
            .cloned()
        {
            return Ok((name, rva, plen));
        }
    }
    let sections = read_pe_sections(path)?;
    for sig in HOOK_SIGS {
        if let Some(w) = want {
            if sig.name != w { continue; }
        }
        let pat = parse_pattern(sig.pattern);
        if let Some(off) = find_pattern_in_file(path, &pat)? {
            let rva = file_offset_to_rva(&sections, off)
                .ok_or_else(|| format!("特征命中在文件偏移 0x{off:x}，但不在任何节区内"))? as usize;
            log::info!("hook: 在 {} 命中 {} 特征，file=0x{off:x} rva=0x{rva:x}", path.display(), sig.name);
            if want.is_none() {
                SIG_CACHE.lock().unwrap().push((key, sig.name, rva, sig.prologue_len));
            }
            return Ok((sig.name, rva, sig.prologue_len));
        }
    }
    Err(format!("未在 {} 中定位到 {} 特征", path.display(), want.unwrap_or("sqlite3_key/codec")))
}

fn scan_dll_cached(path: &Path) -> Result<(&'static str, usize, usize), String> {
    let key = path.to_string_lossy().to_lowercase();
    if let Some((_, name, rva, plen)) = SIG_CACHE
        .lock()
        .unwrap()
        .iter()
        .find(|(p, _, _, _)| *p == key)
        .cloned()
    {
        return Ok((name, rva, plen));
    }
    let sections = read_pe_sections(path)?;
    for sig in HOOK_SIGS {
        let pat = parse_pattern(sig.pattern);
        if let Some(off) = find_pattern_in_file(path, &pat)? {
            let rva = file_offset_to_rva(&sections, off)
                .ok_or_else(|| format!("特征命中在文件偏移 0x{off:x}，但不在任何节区内"))? as usize;
            log::info!(
                "hook: 在 {} 命中 {} 特征，file=0x{off:x} rva=0x{rva:x}",
                path.display(),
                sig.name
            );
            SIG_CACHE
                .lock()
                .unwrap()
                .push((key, sig.name, rva, sig.prologue_len));
            return Ok((sig.name, rva, sig.prologue_len));
        }
    }
    Err(format!(
        "未在 {} 中定位到 sqlite3_key/codec 特征（微信版本可能已更新）",
        path.display()
    ))
}

// ---------------- 内存读写 ----------------

unsafe fn read_remote(h: Handle, addr: usize, len: usize) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; len];
    let mut got = 0usize;
    let ok = ReadProcessMemory(
        h,
        addr as *const c_void,
        buf.as_mut_ptr() as *mut c_void,
        len,
        &mut got,
    );
    if ok != 0 && got == len {
        Some(buf)
    } else {
        None
    }
}

unsafe fn write_remote(h: Handle, addr: usize, data: &[u8]) -> bool {
    let mut written = 0usize;
    WriteProcessMemory(
        h,
        addr as *mut c_void,
        data.as_ptr() as *const c_void,
        data.len(),
        &mut written,
    ) != 0
        && written == data.len()
}

// ---------------- shellcode 构造 ----------------

// cave 布局（固定偏移，方便 shellcode 里引用）
const RING_OFF: usize = 128;
const RING_SLOTS: usize = 16;
const SLOT_SIZE: usize = 40;
const TICKET_OFF: usize = RING_OFF + RING_SLOTS * SLOT_SIZE; // 768
const CAVE_SIZE: usize = 4096;

fn emit_mov_abs64(code: &mut Vec<u8>, reg_opcode: u8, addr: u64) {
    code.push(0x48);
    code.push(reg_opcode);
    code.extend_from_slice(&addr.to_le_bytes());
}

/// 构造 cave 里的代码：
///   保存寄存器 → 分配 ring ticket → 复制 r8 指向的 32 字节 key 到槽位，
///   写入 nKey 与 ticket 序号 → 恢复寄存器 → 执行被覆盖的原始序言 → 跳回 target+prologue_len。
fn build_cave_code(orig: &[u8], cave: usize, target_resume: usize) -> Vec<u8> {
    let ring_addr = (cave + RING_OFF) as u64;
    let ticket_addr = (cave + TICKET_OFF) as u64;
    let mut c: Vec<u8> = Vec::with_capacity(128);
    // push rax rcx rdx rsi rdi
    for b in [0x50u8, 0x51, 0x52, 0x56, 0x57] {
        c.push(b);
    }
    // mov rax, ticket_addr; mov ecx, 1; lock xadd dword ptr [rax], ecx
    emit_mov_abs64(&mut c, 0xB8, ticket_addr);
    c.extend_from_slice(&[0xB9, 0x01, 0x00, 0x00, 0x00]);
    c.extend_from_slice(&[0xF0, 0x0F, 0xC1, 0x08]);
    // mov eax, ecx; and eax, 15; imul eax, eax, 40
    c.extend_from_slice(&[0x89, 0xC8]);
    c.extend_from_slice(&[0x83, 0xE0, 0x0F]);
    c.extend_from_slice(&[0x6B, 0xC0, SLOT_SIZE as u8]);
    // mov rdi, ring_addr; add rdi, rax
    emit_mov_abs64(&mut c, 0xBF, ring_addr);
    c.extend_from_slice(&[0x48, 0x01, 0xC7]);
    // mov rsi, r8; mov ecx, 32; rep movsb
    c.extend_from_slice(&[0x4C, 0x89, 0xC6]);
    c.extend_from_slice(&[0xB9, 0x20, 0x00, 0x00, 0x00]);
    c.extend_from_slice(&[0xF3, 0xA4]);
    // mov dword ptr [rdi], r9d        ; nKey at slot+32 (rdi now slot+32)
    c.extend_from_slice(&[0x44, 0x89, 0x0F]);
    // mov rax, ticket_addr; mov eax, [rax]; mov [rdi+4], eax
    emit_mov_abs64(&mut c, 0xB8, ticket_addr);
    c.extend_from_slice(&[0x8B, 0x00]);
    c.extend_from_slice(&[0x89, 0x47, 0x04]);
    // pop rdi rsi rdx rcx rax
    for b in [0x5F, 0x5E, 0x5A, 0x59, 0x58] {
        c.push(b);
    }
    // 执行被覆盖的原始字节
    c.extend_from_slice(orig);
    // jmp qword ptr [rip+0]; addr64
    c.extend_from_slice(&[0xFF, 0x25, 0x00, 0x00, 0x00, 0x00]);
    c.extend_from_slice(&(target_resume as u64).to_le_bytes());
    debug_assert!(c.len() <= RING_OFF, "cave code too large: {}", c.len());
    c
}

/// 覆盖原函数入口的 17 字节：jmp [rip+0] + addr64 + NOPs
fn build_patch(cave: usize, prologue_len: usize) -> Vec<u8> {
    let mut p = Vec::with_capacity(prologue_len);
    p.extend_from_slice(&[0xFF, 0x25, 0x00, 0x00, 0x00, 0x00]);
    p.extend_from_slice(&(cave as u64).to_le_bytes());
    while p.len() < prologue_len {
        p.push(0x90);
    }
    p
}

// ---------------- Hook 会话 ----------------

pub struct HookSession {
    pid: u32,
    h: Handle,
    target: usize,
    orig: Vec<u8>,
    cave: usize,
    last_ticket: u32,
    seen: HashSet<[u8; 32]>,
    restored: bool,
}

impl HookSession {
    /// 诊断：目标函数地址
    pub fn target_addr(&self) -> usize { self.target }
    /// 诊断：shellcode cave 地址
    pub fn cave_addr(&self) -> usize { self.cave }
    /// 诊断：被覆盖的原始字节数
    pub fn orig_len(&self) -> usize { self.orig.len() }

    pub fn install(pid: u32) -> Result<Self, String> {
        Self::install_named(pid, None)
    }

    /// 按指定特征安装（如强制 sqlite3_key_v2）
    pub fn install_named(pid: u32, want: Option<&str>) -> Result<Self, String> {
        let loc = locate_key_function_named(pid, want)?;
        let target = loc.module_base + loc.rva;
        unsafe {
            let h = OpenProcess(ACCESS_RW, 0, pid);
            if h.is_null() {
                return Err(format!("OpenProcess({pid}, RW) 失败（需要管理员权限）"));
            }
            let orig = match read_remote(h, target, loc.prologue_len) {
                Some(b) => b,
                None => {
                    CloseHandle(h);
                    return Err(format!("读取目标函数入口失败 @0x{target:x}"));
                }
            };
            let cave_ptr = VirtualAllocEx(
                h,
                std::ptr::null_mut(),
                CAVE_SIZE,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            );
            if cave_ptr.is_null() {
                CloseHandle(h);
                return Err("VirtualAllocEx 失败".into());
            }
            let cave = cave_ptr as usize;
            let code = build_cave_code(&orig, cave, target + loc.prologue_len);
            if !write_remote(h, cave, &code) {
                VirtualFreeEx(h, cave_ptr, 0, MEM_RELEASE);
                CloseHandle(h);
                return Err("写入 shellcode 失败".into());
            }
            let patch = build_patch(cave, loc.prologue_len);
            let mut old_prot = 0u32;
            if VirtualProtectEx(
                h,
                target as *mut c_void,
                patch.len(),
                PAGE_EXECUTE_READWRITE,
                &mut old_prot,
            ) == 0
            {
                VirtualFreeEx(h, cave_ptr, 0, MEM_RELEASE);
                CloseHandle(h);
                return Err("VirtualProtectEx(目标) 失败".into());
            }
            let ok = write_remote(h, target, &patch);
            let mut tmp = 0u32;
            VirtualProtectEx(
                h,
                target as *mut c_void,
                patch.len(),
                old_prot,
                &mut tmp,
            );
            if !ok {
                VirtualFreeEx(h, cave_ptr, 0, MEM_RELEASE);
                CloseHandle(h);
                return Err("写入跳转补丁失败".into());
            }
            log::info!(
                "hook: 已安装 pid={pid} 目标={} rva=0x{:x} target=0x{target:x} cave=0x{cave:x} 覆盖{}字节",
                loc.sig_name,
                loc.rva,
                loc.prologue_len
            );
            Ok(Self {
                pid,
                h,
                target,
                orig,
                cave,
                last_ticket: 0,
                seen: HashSet::new(),
                restored: false,
            })
        }
    }


    /// 读取 ring 缓冲区里新出现的 key，用各库 salt/HMAC 验证并返回匹配的库密钥。
    pub fn poll(&mut self, sigs: &[DbSig]) -> HashMap<String, String> {
        let mut out = HashMap::new();
        let ring_addr = self.cave + RING_OFF;
        let Some(ring) = (unsafe { read_remote(self.h, ring_addr, RING_SLOTS * SLOT_SIZE) }) else {
            return out;
        };
        let mut max_ticket = self.last_ticket;
        let mut candidates: Vec<[u8; 32]> = Vec::new();
        for i in 0..RING_SLOTS {
            let off = i * SLOT_SIZE;
            let ticket = u32::from_le_bytes(ring[off + 36..off + 40].try_into().unwrap());
            if ticket == 0 || ticket <= self.last_ticket {
                continue;
            }
            if ticket > max_ticket {
                max_ticket = ticket;
            }
            let nkey = u32::from_le_bytes(ring[off + 32..off + 36].try_into().unwrap());
            if nkey != 32 {
                log::debug!("hook: 捕获到非常规长度 key nKey={nkey}，忽略");
                continue;
            }
            let mut k = [0u8; 32];
            k.copy_from_slice(&ring[off..off + 32]);
            candidates.push(k);
        }
        if max_ticket > self.last_ticket {
            self.last_ticket = max_ticket;
        }
        for k in candidates {
            if !self.seen.insert(k) {
                continue;
            }
            for sig in sigs {
                if out.contains_key(&sig.rel) {
                    continue;
                }
                if crate::wechat::verify_known(&k, sig) {
                    log::info!("hook: 命中库 key {}", sig.rel);
                    out.insert(sig.rel.clone(), hex::encode(k));
                }
            }
        }
        out
    }

    /// 诊断：读 ring 的 ticket 计数器（每执行一次 hook 就 +1）
    pub fn read_ticket(&self) -> u32 {
        let addr = self.cave + TICKET_OFF;
        unsafe {
            match read_remote(self.h, addr, 4) {
                Some(b) if b.len() == 4 => u32::from_le_bytes(b[..4].try_into().unwrap()),
                _ => u32::MAX,
            }
        }
    }

    pub fn unhook(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;
        unsafe {
            let patch_len = self.orig.len();
            let mut old_prot = 0u32;
            if VirtualProtectEx(
                self.h,
                self.target as *mut c_void,
                patch_len,
                PAGE_EXECUTE_READWRITE,
                &mut old_prot,
            ) != 0
            {
                write_remote(self.h, self.target, &self.orig);
                let mut tmp = 0u32;
                VirtualProtectEx(
                    self.h,
                    self.target as *mut c_void,
                    patch_len,
                    old_prot,
                    &mut tmp,
                );
            }
            VirtualFreeEx(self.h, self.cave as *mut c_void, 0, MEM_RELEASE);
            CloseHandle(self.h);
            log::info!("hook: 已还原 pid={} target=0x{:x}", self.pid, self.target);
        }
    }
}

impl Drop for HookSession {
    fn drop(&mut self) {
        self.unhook();
    }
}

/// 多入口 hook：同一进程同时挂 sqlite3CodecAttach 与 sqlite3_key_v2
pub struct MultiHook {
    sessions: Vec<HookSession>,
}

impl MultiHook {
    pub fn install(pid: u32) -> Result<Self, String> {
        let mut sessions = Vec::new();
        for want in ["sqlite3CodecAttach", "sqlite3_key_v2"] {
            match HookSession::install_named(pid, Some(want)) {
                Ok(s) => {
                    log::info!("hook: 双入口 pid={pid} 已挂 {want}");
                    sessions.push(s);
                }
                Err(e) => log::debug!("hook: 双入口 pid={pid} 跳过 {want}: {e}"),
            }
        }
        if sessions.is_empty() {
            return Err("两个特征都没挂上".into());
        }
        Ok(Self { sessions })
    }

    pub fn poll(&mut self, sigs: &[DbSig]) -> HashMap<String, String> {
        let mut out = HashMap::new();
        for s in self.sessions.iter_mut() {
            for (k, v) in s.poll(sigs) {
                out.entry(k).or_insert(v);
            }
        }
        out
    }

    pub fn unhook(&mut self) {
        for s in self.sessions.iter_mut() {
            s.unhook();
        }
    }
}

impl Drop for MultiHook {
    fn drop(&mut self) {
        self.unhook();
    }
}

// ---------------- 对外接口 ----------------

/// 诊断：当前微信版本能否定位到 hook 目标。
pub fn probe(pid: u32) -> Result<String, String> {
    let loc = locate_key_function(pid)?;
    Ok(format!(
        "{} @ rva 0x{:x}（{}）",
        loc.sig_name,
        loc.rva,
        loc.module_path.file_name().and_then(|x| x.to_str()).unwrap_or("Weixin.dll")
    ))
}

/// 在指定进程安装 hook 并轮询抓取密钥；超时或抓齐后自动还原代码页。
pub fn grab_keys(pid: u32, sigs: &[DbSig], timeout_secs: u64) -> HashMap<String, String> {
    let mut out: HashMap<String, String> = HashMap::new();
    if sigs.is_empty() {
        return out;
    }
    let mut sess = match HookSession::install(pid) {
        Ok(s) => s,
        Err(e) => {
            log::warn!("hook: pid={pid} 安装失败：{e}");
            return out;
        }
    };
    let start = Instant::now();
    loop {
        let got = sess.poll(sigs);
        for (k, v) in got {
            out.entry(k).or_insert(v);
        }
        if out.len() >= sigs.len() {
            break;
        }
        if timeout_secs > 0 && start.elapsed().as_secs() >= timeout_secs {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    log::info!(
        "hook: pid={pid} 抓取结束，命中 {}/{}，耗时 {:.1}s",
        out.len(),
        sigs.len(),
        start.elapsed().as_secs_f32()
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pattern_parsing_wildcards() {
        let p = parse_pattern("41 57 ?? 0F");
        assert_eq!(p, vec![Some(0x41), Some(0x57), None, Some(0x0F)]);
        assert!(parse_pattern("zz").is_empty());
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn VirtualAlloc(addr: *mut c_void, size: usize, alloc_type: u32, protect: u32)
            -> *mut c_void;
        fn VirtualFree(addr: *mut c_void, size: usize, free_type: u32) -> i32;
    }

    /// 在本进程里用同样字节形态的假函数验证 cave shellcode、跳转补丁与 ring 读取。
    #[test]
    fn shellcode_records_key_and_restores_flow() {
        unsafe {
            let page = VirtualAlloc(
                std::ptr::null_mut(),
                CAVE_SIZE,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            );
            assert!(!page.is_null());
            let page_addr = page as usize;
            let func = page_addr;
            let cave = page_addr + 512;
            // 假函数：17 字节 NOP 序言 + mov eax,42; ret
            let mut orig = vec![0x90u8; 17];
            orig.extend_from_slice(&[0xB8, 0x2A, 0x00, 0x00, 0x00, 0xC3]);
            std::ptr::copy_nonoverlapping(orig.as_ptr(), func as *mut u8, orig.len());
            let prologue = &orig[..17];

            let code = build_cave_code(prologue, cave, func + 17);
            std::ptr::copy_nonoverlapping(code.as_ptr(), cave as *mut u8, code.len());
            let patch = build_patch(cave, 17);
            std::ptr::copy_nonoverlapping(patch.as_ptr(), func as *mut u8, patch.len());

            let f: extern "system" fn(usize, usize, *const u8, u32) -> usize =
                std::mem::transmute(func);
            let key: [u8; 32] = [
                0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
                0xff, 0x10, 0x21, 0x32, 0x43, 0x54, 0x65, 0x76, 0x87, 0x98, 0xa9, 0xba, 0xcb, 0xdc,
                0xed, 0xfe, 0x0f, 0x1e,
            ];
            let ret = f(0x1111, 0x2222, key.as_ptr(), 32);
            assert_eq!(ret, 42, "原始序言后的代码应继续执行");
            let ring = std::slice::from_raw_parts((cave + RING_OFF) as *const u8, SLOT_SIZE);
            assert_eq!(&ring[..32], &key);
            assert_eq!(u32::from_le_bytes(ring[32..36].try_into().unwrap()), 32);
            assert_eq!(u32::from_le_bytes(ring[36..40].try_into().unwrap()), 1);

            // 还原入口
            std::ptr::copy_nonoverlapping(prologue.as_ptr(), func as *mut u8, prologue.len());
            let _ = f(0, 0, key.as_ptr(), 32);
            VirtualFree(page, 0, MEM_RELEASE);
        }
    }
}
