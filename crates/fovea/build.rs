//! Zero-dependency Win32 `.res` icon resource generator for `fovea.exe`.
//!
//! When building for Windows MSVC, parses `../../assets/icon.ico`, packages all `RT_ICON` frames
//! and primary `RT_GROUP_ICON` (#1) into a standard 32-bit Win32 binary resource file under
//! `OUT_DIR`, and passes it to MSVC `link.exe` for the `fovea` binary target only.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const PRIMARY_ICON_GROUP_ID: u16 = 1;
const RESOURCE_MEMORY_FLAGS: u16 = 0x1030; // MOVEABLE | PURE | DISCARDABLE
const RESOURCE_LANG_NEUTRAL: u16 = 0x0000;

struct IcoFrame<'a> {
    width: u8,
    height: u8,
    color_count: u8,
    reserved: u8,
    planes: u16,
    bit_count: u16,
    bytes_in_res: u32,
    data: &'a [u8],
}

fn read_u16_le(buf: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([buf[offset], buf[offset + 1]])
}

fn read_u32_le(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

fn parse_ico(bytes: &[u8]) -> Result<Vec<IcoFrame<'_>>, String> {
    if bytes.len() < 6 {
        return Err("ICO file is shorter than 6-byte ICONDIR header".to_string());
    }
    let reserved = read_u16_le(bytes, 0);
    let icon_type = read_u16_le(bytes, 2);
    let count = usize::from(read_u16_le(bytes, 4));
    if reserved != 0 || icon_type != 1 || count == 0 {
        return Err(format!(
            "invalid ICONDIR header: reserved={reserved}, type={icon_type}, count={count}"
        ));
    }
    let dir_end = 6usize
        .checked_add(count * 16)
        .ok_or_else(|| "ICO directory length overflow".to_string())?;
    if bytes.len() < dir_end {
        return Err("ICO file truncated inside ICONDIRENTRY table".to_string());
    }

    let mut frames = Vec::with_capacity(count);
    for idx in 0..count {
        let entry = 6 + idx * 16;
        let width = bytes[entry];
        let height = bytes[entry + 1];
        let color_count = bytes[entry + 2];
        let entry_reserved = bytes[entry + 3];
        let planes = read_u16_le(bytes, entry + 4);
        let bit_count = read_u16_le(bytes, entry + 6);
        let bytes_in_res = read_u32_le(bytes, entry + 8);
        let image_offset = read_u32_le(bytes, entry + 12);

        let start = image_offset as usize;
        let len = bytes_in_res as usize;
        let end = start
            .checked_add(len)
            .ok_or_else(|| format!("ICO frame {idx} offset+length overflow"))?;
        if end > bytes.len() || len == 0 {
            return Err(format!(
                "ICO frame {idx} out of bounds: start={start}, len={len}, file_len={}",
                bytes.len()
            ));
        }
        frames.push(IcoFrame {
            width,
            height,
            color_count,
            reserved: entry_reserved,
            planes,
            bit_count,
            bytes_in_res,
            data: &bytes[start..end],
        });
    }
    Ok(frames)
}

fn push_res_entry(
    out: &mut Vec<u8>,
    type_ordinal: u16,
    name_ordinal: u16,
    memory_flags: u16,
    language_id: u16,
    data: &[u8],
) {
    let data_size = u32::try_from(data.len()).expect("Win32 resource data size fits in u32");
    // 32-byte RESOURCEHEADER when both Type and Name are numeric ordinals (0xFFFF + u16).
    out.extend_from_slice(&data_size.to_le_bytes()); // DataSize
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // Type ordinal marker
    out.extend_from_slice(&type_ordinal.to_le_bytes()); // Type ordinal
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // Name ordinal marker
    out.extend_from_slice(&name_ordinal.to_le_bytes()); // Name ordinal
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&memory_flags.to_le_bytes()); // MemoryFlags
    out.extend_from_slice(&language_id.to_le_bytes()); // LanguageId
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    out.extend_from_slice(data);
    let pad = (4 - (data.len() % 4)) % 4;
    out.resize(out.len() + pad, 0);
}

fn build_win32_res(frames: &[IcoFrame<'_>]) -> Vec<u8> {
    let mut out = Vec::new();

    // Mandatory 32-byte empty header identifying a 32-bit Win32 binary `.res` stream.
    push_res_entry(&mut out, 0, 0, 0, 0, &[]);

    // Individual RT_ICON resources with 1-based ordinals 1..=N.
    for (idx, frame) in frames.iter().enumerate() {
        let icon_id = u16::try_from(idx + 1).expect("icon ordinal fits in u16");
        push_res_entry(
            &mut out,
            RT_ICON,
            icon_id,
            RESOURCE_MEMORY_FLAGS,
            RESOURCE_LANG_NEUTRAL,
            frame.data,
        );
    }

    // Primary RT_GROUP_ICON (#1): 6-byte GRPICONDIR + N × 14-byte GRPICONDIRENTRY.
    let count = u16::try_from(frames.len()).expect("group icon count fits in u16");
    let mut group_dir = Vec::with_capacity(6 + frames.len() * 14);
    group_dir.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    group_dir.extend_from_slice(&1u16.to_le_bytes()); // idType = ICO
    group_dir.extend_from_slice(&count.to_le_bytes()); // idCount
    for (idx, frame) in frames.iter().enumerate() {
        let icon_id = u16::try_from(idx + 1).expect("icon ordinal fits in u16");
        group_dir.push(frame.width);
        group_dir.push(frame.height);
        group_dir.push(frame.color_count);
        group_dir.push(frame.reserved);
        group_dir.extend_from_slice(&frame.planes.to_le_bytes());
        group_dir.extend_from_slice(&frame.bit_count.to_le_bytes());
        group_dir.extend_from_slice(&frame.bytes_in_res.to_le_bytes());
        group_dir.extend_from_slice(&icon_id.to_le_bytes()); // nId (u16, replaces dwImageOffset)
    }

    push_res_entry(
        &mut out,
        RT_GROUP_ICON,
        PRIMARY_ICON_GROUP_ID,
        RESOURCE_MEMORY_FLAGS,
        RESOURCE_LANG_NEUTRAL,
        &group_dir,
    );

    out
}

fn main() {
    println!("cargo:rerun-if-changed=../../assets/icon.ico");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_os != "windows" || target_env != "msvc" {
        return;
    }

    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"));
    let ico_path = manifest_dir.join("../../assets/icon.ico");
    let ico_bytes = fs::read(&ico_path)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", ico_path.display()));
    let frames = parse_ico(&ico_bytes)
        .unwrap_or_else(|err| panic!("invalid ICO asset {}: {err}", ico_path.display()));
    let res_bytes = build_win32_res(&frames);

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR must be set"));
    let res_path = out_dir.join("fovea_icon.res");
    write_if_changed(&res_path, &res_bytes);

    println!("cargo:rustc-link-arg-bin=fovea={}", res_path.display());
}

fn write_if_changed(path: &Path, bytes: &[u8]) {
    if fs::read(path).ok().as_deref() == Some(bytes) {
        return;
    }
    fs::write(path, bytes)
        .unwrap_or_else(|err| panic!("failed to write {}: {err}", path.display()));
}
