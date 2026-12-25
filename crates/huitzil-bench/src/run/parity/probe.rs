// SPDX-License-Identifier: MPL-2.0
use super::*;
// Split top-level objects without treating braces in the hex dump as JSON.
fn objects<'a>(json: &'a str, array: &str) -> Result<Vec<&'a str>, String> {
    let (_, rest) = json
        .rsplit_once(&format!("\"{array}\""))
        .ok_or("missing ffprobe array")?;
    let mut rows = vec![];
    let mut start = 0;
    let mut depth = 0;
    let (mut quoted, mut escape) = (false, false);
    for (i, b) in rest.bytes().enumerate() {
        if escape {
            escape = false;
            continue;
        }
        if quoted && b == b'\\' {
            escape = true;
            continue;
        }
        if b == b'"' {
            quoted = !quoted;
            continue;
        }
        if quoted {
            continue;
        }
        match b {
            b'{' => {
                if depth == 0 {
                    start = i + 1
                }
                depth += 1
            }
            b'}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    rows.push(&rest[start..i])
                }
            }
            b']' if depth == 0 => return Ok(rows),
            _ => (),
        }
    }
    Err("incomplete ffprobe output".into())
}
pub(super) fn field<'a>(o: &'a str, key: &str) -> Option<&'a str> {
    let v = o
        .split_once(&format!("\"{key}\""))?
        .1
        .trim_start()
        .strip_prefix(':')?
        .trim_start();
    let v = v.split([',', '\n', '}']).next()?.trim().trim_matches('"');
    (!matches!(v, "N/A" | "null")).then_some(v)
}
pub(super) const META: [&str; 6] = [
    "codec_name",
    "sample_rate",
    "channels",
    "width",
    "height",
    "extradata_hash",
];
pub(super) fn probe(s: &Settings) -> Result<Vec<Stream>, String> {
    let payload = if s.payload { ",data_hash,data" } else { "" };
    let entries = format!(
        concat!(
            "stream=index,codec_type,codec_name,time_base,extradata,extradata_hash,width,height,channels,sample_rate,",
            "start_time,avg_frame_rate,r_frame_rate,sample_aspect_ratio,field_order,color_primaries,color_transfer,color_space,color_range,profile,level,bits_per_sample,bits_per_raw_sample",
            ":stream_disposition=:stream_tags=language:stream_side_data:packet=stream_index,pos,pts,dts,duration,size,flags{}",
            ":packet_side_data=side_data_type,skip_samples,discard_padding:packet_tags="
        ),
        payload
    );
    let out = Command::new(s.program("ffprobe"))
        .args([
            "-v",
            "error",
            "-show_streams",
            "-show_packets",
            "-show_data",
            "-show_data_hash",
            "sha256",
            "-show_entries",
            &entries,
            "-of",
            "json",
            "-protocol_whitelist",
            "file,crypto,data",
        ])
        .arg(&s.file)
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err("ffprobe failed".into());
    }
    let json = std::str::from_utf8(&out.stdout).map_err(|_| "invalid ffprobe output")?;
    let mut streams = vec![];
    for o in objects(json, "streams")? {
        let (n, d) = field(o, "time_base")
            .and_then(|v| v.split_once('/'))
            .ok_or("missing clock")?;
        let number = |v: &str| v.parse::<u32>().map_err(|_| "invalid number");
        let frame = if field(o, "codec_type") == Some("video") {
            let out = Command::new(s.program("ffprobe"))
                .args([
                    "-v",
                    "error",
                    "-select_streams",
                    field(o, "index").ok_or("missing index")?,
                    "-read_intervals",
                    "%+#16",
                    "-show_frames",
                    "-show_entries",
                    "frame=:frame_side_data",
                    "-of",
                    "json",
                    "-protocol_whitelist",
                    "file,crypto,data",
                ])
                .arg(&s.file)
                .output()
                .map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err("ffprobe frame probe failed".into());
            }
            let json = String::from_utf8(out.stdout).map_err(|_| "invalid frame output")?;
            objects(&json, "frames")?
                .first()
                .copied()
                .unwrap_or_default()
                .to_owned()
        } else {
            String::new()
        };
        streams.push(Stream {
            details: probe_details(o, &frame),
            id: number(field(o, "index").ok_or("missing index")?)?,
            kind: field(o, "codec_type")
                .filter(|k| matches!(*k, "video" | "audio" | "subtitle"))
                .unwrap_or("other")
                .into(),
            base: (number(n)?, number(d)?),
            extradata: vec![],
            fields: META.map(|k| field(o, k).map(str::to_owned)),
            packets: vec![],
        })
    }
    for o in objects(json, "packets")? {
        let num = |k| {
            field(o, k)
                .map(str::parse::<i64>)
                .transpose()
                .map_err(|_| "invalid packet number")
        };
        let id = num("stream_index")?.ok_or("missing stream index")?;
        let stream = streams
            .iter_mut()
            .find(|t| i64::from(t.id) == id)
            .ok_or("unknown stream")?;
        stream.packets.push(Row {
            pes_start: num("pos")?.is_some() && o.contains("\"MPEGTS Stream ID\""),
            hash: field(o, "data_hash").map(str::to_owned),
            data: if s.payload { dump(o, "data") } else { vec![] },
            times: [num("pts")?, num("dts")?, num("duration")?],
            size: num("size")?.ok_or("missing size")? as usize,
            key: field(o, "flags").ok_or("missing flags")?.contains('K'),
            trim: [
                num("skip_samples")?.unwrap_or_default() as u32,
                num("discard_padding")?.unwrap_or_default() as u32,
            ],
        });
    }
    Ok(streams)
}
