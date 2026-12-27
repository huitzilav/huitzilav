// SPDX-License-Identifier: MPL-2.0 AND Apache-2.0
//
// Translated to Rust and modified from Apple's ALAC reference decoder
// (github.com/macosforge/alac, commit c38887c, codec/ALACDecoder.cpp and
// codec/ALACAudioTypes.h).
// Copyright (c) 2011 Apple Inc. All rights reserved.
// Licensed under the Apache License, Version 2.0 (see LICENSES/Apache-2.0.txt).

/// Maximum samples per packet accepted in settings and partial frame headers.
pub const MAX_FRAME_LENGTH: u32 = 65_536;

/// Validated fields from the 24-byte ALACSpecificConfig.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub frame_length: u32,
    pub bit_depth: u8,
    pub pb: u8,
    pub mb: u8,
    pub kb: u8,
    pub channels: u8,
    pub sample_rate: u32,
}

impl Settings {
    /// Parses `ALACSpecificConfig` from bare extradata or wrapped in `frma` and/or `alac` atoms.
    /// Any trailing channel layout box (`chan`) or terminator atom is ignored. (AUD-D20)
    pub fn parse(mut data: &[u8]) -> Option<Self> {
        if data.len() >= 12 && &data[4..8] == b"frma" {
            data = &data[12..];
        }
        if data.len() >= 12 && &data[4..8] == b"alac" {
            data = &data[12..];
        }
        if data.len() < 24 {
            return None;
        }
        let frame_length = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
        let compatible_version = data[4];
        let bit_depth = data[5];
        let pb = data[6];
        let mb = data[7];
        let kb = data[8];
        let channels = data[9];
        let sample_rate = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);

        if compatible_version != 0
            || frame_length == 0
            || frame_length > MAX_FRAME_LENGTH
            || !matches!(bit_depth, 16 | 20 | 24 | 32)
            || kb == 0
            || kb > 31
            || channels == 0
            || channels > 8
            || sample_rate == 0
        {
            return None;
        }
        Some(Self {
            frame_length,
            bit_depth,
            pb,
            mb,
            kb,
            channels,
            sample_rate,
        })
    }
}
