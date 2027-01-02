use std::env;
use std::fs;
use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=assets/clipash.ico");
    println!("cargo:rerun-if-changed=build.rs");

    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let manifest_dir = env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set");
        let manifest_path = Path::new(&manifest_dir).join("app.manifest");
        assert!(manifest_path.exists(), "app.manifest not found");

        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
            manifest_path.display()
        );
        println!("cargo:rustc-link-arg-bins=/MANIFESTUAC:NO");

        let ico_path = Path::new(&manifest_dir).join("assets").join("clipash.ico");
        if ico_path.exists() {
            let ico_bytes = fs::read(&ico_path).expect("failed to read assets/clipash.ico");
            let res_bytes = build_icon_res(&ico_bytes);
            let out_dir = env::var("OUT_DIR").expect("OUT_DIR not set");
            let res_path = Path::new(&out_dir).join("clipash_icon.res");
            fs::write(&res_path, res_bytes).expect("failed to write clipash_icon.res");
            println!("cargo:rustc-link-arg-bins={}", res_path.display());
        }
    }
}

/// Converts a standard Windows `.ico` file into a 32-bit binary `.res` resource file containing
/// `RT_ICON` entries (IDs `1..=N`) and `RT_GROUP_ICON` (ID `1`) with zero external dependencies.
fn build_icon_res(ico: &[u8]) -> Vec<u8> {
    assert!(ico.len() >= 6, "invalid .ico: too short");
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    assert_eq!(ico_type, 1, "invalid .ico: expected icon type 1");
    assert!(count > 0, "invalid .ico: contains 0 images");
    assert!(
        ico.len() >= 6 + count * 16,
        "invalid .ico: truncated directory"
    );

    let mut res = Vec::with_capacity(ico.len() + 512);
    // 32-byte Win32 .res header marker.
    append_res_entry(&mut res, 0, 0, &[], 0, 0);

    let mut group_dir = Vec::with_capacity(6 + count * 14);
    group_dir.extend_from_slice(&0_u16.to_le_bytes()); // idReserved
    group_dir.extend_from_slice(&1_u16.to_le_bytes()); // idType (ICO)
    group_dir.extend_from_slice(&(count as u16).to_le_bytes()); // idCount

    for idx in 0..count {
        let dir_off = 6 + idx * 16;
        let entry = &ico[dir_off..dir_off + 16];
        let bytes_in_res = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let img_offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        assert!(
            img_offset + bytes_in_res <= ico.len(),
            "invalid .ico: image entry {idx} out of bounds"
        );

        let icon_id = (idx + 1) as u16;
        // RT_ICON = 3
        append_res_entry(
            &mut res,
            3,
            icon_id,
            &ico[img_offset..img_offset + bytes_in_res],
            0x1010,
            0x0409,
        );

        // GRPICONDIRENTRY: first 12 bytes of ICONDIRENTRY + u16 nId
        group_dir.extend_from_slice(&entry[0..12]);
        group_dir.extend_from_slice(&icon_id.to_le_bytes());
    }

    // RT_GROUP_ICON = 14, resource ID = 1 (primary executable icon)
    append_res_entry(&mut res, 14, 1, &group_dir, 0x1010, 0x0409);
    res
}

fn append_res_entry(
    out: &mut Vec<u8>,
    res_type: u16,
    res_id: u16,
    data: &[u8],
    mem_flags: u16,
    lang_id: u16,
) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // DataSize
    out.extend_from_slice(&32_u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&0xFFFF_u16.to_le_bytes()); // Numeric Type marker
    out.extend_from_slice(&res_type.to_le_bytes()); // Type ID
    out.extend_from_slice(&0xFFFF_u16.to_le_bytes()); // Numeric Name marker
    out.extend_from_slice(&res_id.to_le_bytes()); // Name ID
    out.extend_from_slice(&0_u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&mem_flags.to_le_bytes()); // MemoryFlags
    out.extend_from_slice(&lang_id.to_le_bytes()); // LanguageId
    out.extend_from_slice(&0_u32.to_le_bytes()); // Version
    out.extend_from_slice(&0_u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}
