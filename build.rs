// Put the manifest and the icons into the program file. The manifest gives the current Windows
// look for buttons and menus, and sharp text on high-DPI screens.
use std::path::Path;

/// The icons, in the order of their numbers from 1. Explorer shows the first one.
const ICONS: [&str; 5] = ["app", "tray-on", "tray-off", "tray-paused", "tray-saved"];

/// One entry of a resource file. `kind` 3 = picture, 14 = list of pictures.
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

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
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
    let out = Path::new(&std::env::var("OUT_DIR").unwrap()).join("icons.res");
    std::fs::write(&out, res).unwrap();
    println!("cargo:rustc-link-arg-bins={}", out.display());

    // Only the window and the popups draw and use the network. The recorder must not load these libraries.
    for dll in ["d2d1", "dwrite", "dwmapi", "propsys", "version", "winhttp"] {
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{dll}.dll");
    }
    println!("cargo:rustc-link-arg-bins=delayimp.lib");
}
