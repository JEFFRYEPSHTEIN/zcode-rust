use std::{env, fs, path::PathBuf};

fn write_res_entry(out: &mut Vec<u8>, res_type: u16, res_id: u16, data: &[u8]) {
    let data_size = data.len() as u32;
    let header_size: u32 = 32;
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&header_size.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0x1030u16.to_le_bytes());
    out.extend_from_slice(&0x0409u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(data);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

fn build_icon_res(ico: &[u8]) -> Result<Vec<u8>, String> {
    if ico.len() < 6 {
        return Err("ICO file too short".into());
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if reserved != 0 || ico_type != 1 || count == 0 || ico.len() < 6 + count * 16 {
        return Err("Invalid ICO header".into());
    }

    let mut res = Vec::with_capacity(ico.len() + 1024);
    res.extend_from_slice(&0u32.to_le_bytes());
    res.extend_from_slice(&32u32.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&0u32.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&0u32.to_le_bytes());
    res.extend_from_slice(&0u32.to_le_bytes());

    let mut grp = Vec::with_capacity(6 + count * 14);
    grp.extend_from_slice(&ico[0..6]);

    for i in 0..count {
        let off = 6 + i * 16;
        let entry = &ico[off..off + 16];
        let bytes_in_res = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let image_offset =
            u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        let end = image_offset
            .checked_add(bytes_in_res)
            .ok_or_else(|| "ICO offset overflow".to_string())?;
        if end > ico.len() {
            return Err("ICO image data out of bounds".into());
        }
        let icon_id = (i + 1) as u16;
        write_res_entry(&mut res, 3, icon_id, &ico[image_offset..end]);
        grp.extend_from_slice(&entry[0..12]);
        grp.extend_from_slice(&icon_id.to_le_bytes());
    }

    write_res_entry(&mut res, 14, 1, &grp);
    Ok(res)
}

fn main() {
    println!("cargo:rerun-if-changed=../zcode-desktop/assets/app_icon.ico");
    println!("cargo:rerun-if-changed=payload.zpak");
    println!("cargo:rerun-if-env-changed=ZCODE_SETUP_PAYLOAD");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

    // Resolve embedded payload path (or emit an empty marker for `cargo check`).
    let payload_dest = out_dir.join("payload.zpak");
    let candidate = env::var_os("ZCODE_SETUP_PAYLOAD")
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest_dir.join("payload.zpak"));
    if candidate.is_file() {
        fs::copy(&candidate, &payload_dest).expect("failed to stage payload.zpak");
    } else {
        fs::write(&payload_dest, b"").expect("failed to write empty payload placeholder");
        println!(
            "cargo:warning=No payload.zpak found at {}; built stub installer.",
            candidate.display()
        );
    }

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let ico_path = manifest_dir.join("../zcode-desktop/assets/app_icon.ico");
    if let Ok(ico_bytes) = fs::read(&ico_path) {
        if let Ok(res_bytes) = build_icon_res(&ico_bytes) {
            let res_path = out_dir.join("app_icon.res");
            fs::write(&res_path, res_bytes).expect("failed to write app_icon.res");
            println!(
                "cargo:rustc-link-arg-bin=zcode-setup={}",
                res_path.display()
            );
        }
    }
}
