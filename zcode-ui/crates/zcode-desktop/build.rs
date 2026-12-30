use std::{env, fs, path::PathBuf};

fn write_res_entry(out: &mut Vec<u8>, res_type: u16, res_id: u16, data: &[u8]) {
    let data_size = data.len() as u32;
    let header_size: u32 = 32;
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(&header_size.to_le_bytes());
    // Type = numeric ordinal
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_type.to_le_bytes());
    // Name = numeric ordinal
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&res_id.to_le_bytes());
    // DataVersion (4), MemoryFlags (2), LanguageId (2), Version (4), Characteristics (4)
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
    if reserved != 0 || ico_type != 1 || count == 0 {
        return Err("Invalid ICO header".into());
    }
    if ico.len() < 6 + count * 16 {
        return Err("ICO directory truncated".into());
    }

    let mut res = Vec::with_capacity(ico.len() + 1024);
    // Standard 32-byte Win32 .res file signature header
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
        write_res_entry(&mut res, 3, icon_id, &ico[image_offset..end]); // RT_ICON = 3
        grp.extend_from_slice(&entry[0..12]);
        grp.extend_from_slice(&icon_id.to_le_bytes());
    }

    write_res_entry(&mut res, 14, 1, &grp); // RT_GROUP_ICON = 14, ID = 1
    Ok(res)
}

fn main() {
    println!("cargo:rerun-if-changed=assets/app_icon.ico");
    println!("cargo:rerun-if-changed=assets/app_icon_64x64.rgba");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let ico_path = manifest_dir.join("assets").join("app_icon.ico");
    let Ok(ico_bytes) = fs::read(&ico_path) else {
        println!(
            "cargo:warning=Missing Windows app icon at {}",
            ico_path.display()
        );
        return;
    };

    match build_icon_res(&ico_bytes) {
        Ok(res_bytes) => {
            let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
            let res_path = out_dir.join("app_icon.res");
            fs::write(&res_path, res_bytes).expect("failed to write app_icon.res");
            println!(
                "cargo:rustc-link-arg-bin=zcode-desktop={}",
                res_path.display()
            );
        }
        Err(err) => {
            println!("cargo:warning=Failed to build Windows icon resource: {err}");
        }
    }
}
