// Put the manifest and the icons into the program file. The manifest gives the current Windows
// look for buttons and menus, and sharp text on high-DPI screens.
use std::path::Path;

/// The icons, in the order of their numbers from 1. Explorer shows the first one.
const ICONS: [&str; 5] = ["app", "tray-on", "tray-off", "tray-paused", "tray-saved"];

/// One entry of a resource file. `kind` 3 = picture, 14 = list of pictures, 16 = name and version.
fn entry(out: &mut Vec<u8>, kind: u16, id: u16, data: &[u8]) {
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(32u32.to_le_bytes());
    for v in [0xffff, kind, 0xffff, id] {
        out.extend(v.to_le_bytes());
    }
    // Version, flags, language, version, characteristics.
    out.extend(0u32.to_le_bytes());
    out.extend(0x1010u16.to_le_bytes());
    out.extend([0; 10]);
    out.extend(data);
    out.resize(out.len().next_multiple_of(4), 0);
}

/// One part of the name and version: its length, the length of its value, its kind (1 = text), its name, the value and more parts.
fn part(name: &str, text: bool, value: &[u8], parts: &[Vec<u8>]) -> Vec<u8> {
    let len = if text { value.len() / 2 } else { value.len() };
    let mut out = vec![0, 0];
    out.extend((len as u16).to_le_bytes());
    out.extend((text as u16).to_le_bytes());
    out.extend(wide(name));
    for p in std::iter::once(value).chain(parts.iter().map(|p| &p[..])) {
        out.resize(out.len().next_multiple_of(4), 0);
        out.extend(p);
    }
    let all = out.len() as u16;
    out[..2].copy_from_slice(&all.to_le_bytes());
    out
}

fn wide(s: &str) -> Vec<u8> {
    s.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
}

/// The name and version that Explorer and Task Manager show.
fn about() -> Vec<u8> {
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let n: Vec<u32> = version.split(['.', '-']).map(|p| p.parse().unwrap_or(0)).collect();
    let (high, low) = (n[0] << 16 | n[1], n[2] << 16);
    // Signature, layout, version of the file and of the product, flags (2), Windows, program, kind, date (2).
    let fixed: Vec<u8> = [0xfeef04bd, 0x10000, high, low, high, low, 0x3f, 0, 0x40004, 1, 0, 0, 0].iter().flat_map(|v: &u32| v.to_le_bytes()).collect();
    let texts = [("FileDescription", "OpenClip"), ("ProductName", "OpenClip"), ("OriginalFilename", "openclip.exe"), ("FileVersion", &version), ("ProductVersion", &version)];
    // US English, Unicode.
    let table = part("040904b0", true, &[], &texts.map(|(k, v)| part(k, true, &wide(v), &[])));
    let lang = part("Translation", false, &[0x09, 0x04, 0xb0, 0x04], &[]);
    part("VS_VERSION_INFO", false, &fixed, &[part("StringFileInfo", true, &[], &[table]), part("VarFileInfo", true, &[], &[lang])])
}

#[link(name = "cabinet", kind = "raw-dylib")]
extern "system" {
    fn CreateCompressor(kind: u32, memory: *const u8, handle: *mut isize) -> i32;
    fn Compress(handle: isize, data: *const u8, len: usize, out: *mut u8, room: usize, done: *mut usize) -> i32;
}

/// Both weights of the font together, compressed by Windows (5 = LZMS). `gfx.rs` unpacks them.
fn fonts(dir: &str) -> Vec<u8> {
    let mut all = vec![];
    for name in ["funnel-400.ttf", "funnel-600.ttf"] {
        let file = Path::new(dir).join("assets").join(name);
        println!("cargo:rerun-if-changed={}", file.display());
        all.extend(std::fs::read(&file).unwrap());
    }
    let (mut out, mut handle, mut done) = (vec![0; all.len()], 0, 0);
    unsafe {
        assert!(CreateCompressor(5, std::ptr::null(), &mut handle) != 0, "no compressor");
        assert!(Compress(handle, all.as_ptr(), all.len(), out.as_mut_ptr(), out.len(), &mut done) != 0, "fonts not compressed");
    }
    out.truncate(done);
    out
}

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let target = std::env::var("OUT_DIR").unwrap();
    std::fs::write(Path::new(&target).join("fonts.bin"), fonts(&dir)).unwrap();
    println!("cargo:rerun-if-changed=openclip.manifest");
    // This part of the C library is in each Windows 10 and 11. It would add 100 KB. The rest goes into the program.
    println!("cargo:rustc-link-arg-bins=/NODEFAULTLIB:libucrt.lib");
    println!("cargo:rustc-link-arg-bins=/DEFAULTLIB:ucrt.lib");
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{dir}\\openclip.manifest");

    // A resource file starts with an empty entry.
    let mut res = vec![0, 0, 0, 0, 32, 0, 0, 0, 0xff, 0xff, 0, 0, 0xff, 0xff, 0, 0];
    res.resize(32, 0);
    let mut done = Vec::<Vec<u8>>::new();
    for (i, name) in ICONS.iter().enumerate() {
        let file = Path::new(&dir).join("assets").join(format!("{name}.ico"));
        println!("cargo:rerun-if-changed={}", file.display());
        let ico = std::fs::read(&file).unwrap();
        let mut list = ico[..6].to_vec();
        for e in ico[6..6 + 16 * ico[4] as usize].chunks(16) {
            let at = |i: usize| u32::from_le_bytes(e[i..i + 4].try_into().unwrap()) as usize;
            // The icon of the program and the one of the tray share their small pictures.
            let pic = &ico[at(12)..at(12) + at(8)];
            let nr = done.iter().position(|d| d == pic).unwrap_or(done.len()) as u16 + 1;
            if nr as usize > done.len() {
                entry(&mut res, 3, nr, pic);
                done.push(pic.to_vec());
            }
            list.extend(&e[..12]);
            list.extend(nr.to_le_bytes());
        }
        entry(&mut res, 14, i as u16 + 1, &list);
    }
    entry(&mut res, 16, 1, &about());
    let out = Path::new(&target).join("icons.res");
    std::fs::write(&out, res).unwrap();
    println!("cargo:rustc-link-arg-bins={}", out.display());

    // Only the window and the popups draw and use the network. The recorder must not load these libraries.
    for dll in ["cabinet", "d2d1", "dwrite", "dwmapi", "propsys", "version", "winhttp"] {
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{dll}.dll");
    }
    println!("cargo:rustc-link-arg-bins=delayimp.lib");
}
