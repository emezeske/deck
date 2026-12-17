//! Embeds Deck's icon (`assets/app-icon/deck.ico`) in the Windows client, so
//! Explorer, the taskbar and the window show it.
//!
//! The icon becomes a compiled resource file (`.res`), written here rather
//! than by a resource compiler or a crate, since the format is small: an
//! `RT_ICON` resource per image and an `RT_GROUP_ICON` listing them. The
//! group is resource 1, which is the one GPUI loads for its windows and the
//! first, which Explorer shows. The MSVC linker takes a `.res` file as input
//! directly.

use std::error::Error;
use std::path::PathBuf;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
/// MOVEABLE | PURE | DISCARDABLE, the flags resource compilers give icons.
const MEMORY_FLAGS: u16 = 0x1030;
const LANGUAGE_US_ENGLISH: u16 = 0x0409;

fn main() -> Result<(), Box<dyn Error>> {
    let icon =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?).join("../../assets/app-icon/deck.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    let windows = std::env::var("CARGO_CFG_TARGET_OS")? == "windows";
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV")? == "msvc";
    if !(windows && msvc) {
        return Ok(());
    }
    let resource = resource_file(&std::fs::read(&icon)?)?;
    let output = PathBuf::from(std::env::var("OUT_DIR")?).join("deck-icon.res");
    std::fs::write(&output, resource)?;
    println!("cargo:rustc-link-arg-bins={}", output.display());
    Ok(())
}

/// One image of an `.ico` file: its 16-byte directory entry and its bytes.
struct IconImage<'a> {
    entry: &'a [u8],
    data: &'a [u8],
}

fn read_u16(bytes: &[u8], at: usize) -> Result<u16, Box<dyn Error>> {
    let pair = bytes.get(at..at + 2).ok_or("the .ico file is truncated")?;
    Ok(u16::from_le_bytes([pair[0], pair[1]]))
}

fn read_u32(bytes: &[u8], at: usize) -> Result<u32, Box<dyn Error>> {
    let quad = bytes.get(at..at + 4).ok_or("the .ico file is truncated")?;
    Ok(u32::from_le_bytes([quad[0], quad[1], quad[2], quad[3]]))
}

fn icon_images(ico: &[u8]) -> Result<Vec<IconImage<'_>>, Box<dyn Error>> {
    if read_u16(ico, 0)? != 0 || read_u16(ico, 2)? != 1 {
        return Err("not an .ico file".into());
    }
    let count = usize::from(read_u16(ico, 4)?);
    (0..count)
        .map(|index| {
            let at = 6 + 16 * index;
            let entry = ico.get(at..at + 16).ok_or("the .ico file is truncated")?;
            let size = read_u32(ico, at + 8)? as usize;
            let offset = read_u32(ico, at + 12)? as usize;
            let data = ico
                .get(offset..offset + size)
                .ok_or("an .ico image runs past the file")?;
            Ok(IconImage { entry, data })
        })
        .collect()
}

fn resource_file(ico: &[u8]) -> Result<Vec<u8>, Box<dyn Error>> {
    let images = icon_images(ico)?;
    let mut output = Vec::new();
    // A .res file starts with an empty resource.
    push_resource(&mut output, 0, 0, 0, 0, &[]);
    for (index, image) in images.iter().enumerate() {
        let id = u16::try_from(index + 1)?;
        push_resource(
            &mut output,
            RT_ICON,
            id,
            MEMORY_FLAGS,
            LANGUAGE_US_ENGLISH,
            image.data,
        );
    }
    // The group: a directory like the .ico's own, whose entries name the
    // RT_ICON resources by id instead of giving file offsets.
    let mut group = Vec::new();
    group.extend_from_slice(&0_u16.to_le_bytes());
    group.extend_from_slice(&1_u16.to_le_bytes());
    group.extend_from_slice(&u16::try_from(images.len())?.to_le_bytes());
    for (index, image) in images.iter().enumerate() {
        // Width, height, colors, reserved, planes, bit count and size, as
        // in the .ico entry; then the id.
        group.extend_from_slice(&image.entry[..12]);
        group.extend_from_slice(&u16::try_from(index + 1)?.to_le_bytes());
    }
    push_resource(
        &mut output,
        RT_GROUP_ICON,
        1,
        MEMORY_FLAGS,
        LANGUAGE_US_ENGLISH,
        &group,
    );
    Ok(output)
}

/// Appends one resource: a 32-byte header naming its type and id by
/// ordinal, then its data, padded to a 4-byte boundary.
fn push_resource(
    output: &mut Vec<u8>,
    kind: u16,
    id: u16,
    memory_flags: u16,
    language: u16,
    data: &[u8],
) {
    let size = u32::try_from(data.len()).unwrap_or(u32::MAX);
    output.extend_from_slice(&size.to_le_bytes());
    output.extend_from_slice(&32_u32.to_le_bytes());
    output.extend_from_slice(&0xFFFF_u16.to_le_bytes());
    output.extend_from_slice(&kind.to_le_bytes());
    output.extend_from_slice(&0xFFFF_u16.to_le_bytes());
    output.extend_from_slice(&id.to_le_bytes());
    output.extend_from_slice(&0_u32.to_le_bytes());
    output.extend_from_slice(&memory_flags.to_le_bytes());
    output.extend_from_slice(&language.to_le_bytes());
    output.extend_from_slice(&0_u32.to_le_bytes());
    output.extend_from_slice(&0_u32.to_le_bytes());
    output.extend_from_slice(data);
    while !output.len().is_multiple_of(4) {
        output.push(0);
    }
}
