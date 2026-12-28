// SPDX-License-Identifier: MPL-2.0
//! CC-D08. Most single bytes agree with ASCII.
pub(super) fn basic(b: u8) -> char {
    match b {
        0x2a => 'á',
        0x5c => 'é',
        0x5e => 'í',
        0x5f => 'ó',
        0x60 => 'ú',
        0x7b => 'ç',
        0x7c => '÷',
        0x7d => 'Ñ',
        0x7e => 'ñ',
        0x7f => '■',
        _ => char::from(b),
    }
}

// The transparent space leaves a hole in the row.
pub(super) fn double(a: u8, b: u8) -> char {
    let letters = match a {
        0x11 => "®°½¿™¢£♪à\0èâêîôû",
        0x12 => "ÁÉÓÚÜü´¡*‘-©℠·“”ÀÂÇÈÊËëÎÏïÔÙùÛ«»",
        _ => r"ÃãÍÌìÒòÕõ{}\^_|~ÄäÖöß¥¤¦ÅåØø┌┐└┘",
    };
    letters
        .chars()
        .nth((b & if a == 17 { 15 } else { 31 }) as usize)
        .unwrap()
}
