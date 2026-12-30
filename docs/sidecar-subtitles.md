# Sidecar subtitles and fonts

The engine reads subtitles that come as their own file (`.srt`, `.vtt`, `.ass`, `.ssa`, `.sup`) and gives the host the fonts that are embedded in
an ASS file. A sidecar looks to the host like a subtitle track inside a Matroska file, so the host needs only one subtitle path.

Such files are common next to videos in personal libraries. Media servers use them as well: Silo for example offers every subtitle track
at its own address, for direct play, remuxes and HLS.

The [rules](rules/subtitles.md) list each behaviour with its source and test. The C side is in [capi.md](capi.md#standalone-subtitles).

## What the engine does, and what it doesn't

| Engine | Host |
|---|---|
| Recognise the format, read the file, return timed packets | Find the files: names, folders, server lists, language and "forced" guesses from the name |
| Convert text to UTF-8 | Say which old encoding to assume, if it knows better than the default |
| Return the events active at a seek target | Keep the subtitle in step with the video, including a user delay |
| List and extract fonts embedded in an ASS file or a Matroska file | Find font files elsewhere, choose fallbacks, register them with the renderer |
| Split PGS into display sets | Decode and draw |

The engine doesn't read folders or open addresses by itself. Each sidecar is one more `ByteSource` from the host.

## One sidecar is one small demuxer

`huitzil-container` has four formats for this, each behind its own cargo feature and opened through `AnyDemuxer` like any other:
`srt`, `webvtt`, `ass` (covers SSA) and `sup`. Each has exactly one subtitle track.

In the C interface a sidecar needs no calls of its own: `huitzil_open` with the subtitle's I/O descriptor, then `huitzil_read_packet` and
`huitzil_seek`. The host opens one handle for the video and one per active sidecar.

Sidecars are not attached to the video's handle, for three reasons. They live at other addresses with their own authorisation. They can be
added or removed during playback. And a slow subtitle server must never hold up the video.

### Packets

| Format | Extradata | Packet data | `pts`, `duration` |
|---|---|---|---|
| SRT | none | The cue's text, line breaks as `\n`, without number and time line | From the time line |
| WebVTT | Header with its `STYLE` and `REGION` blocks | The cue's text, with times inside it counted from the start of the cue. Cue settings and identifier as side data | From the time line |
| ASS / SSA | Script Info, styles and the head of the events section with its `Format:` line | `ReadOrder,Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text`, as in Matroska | From `Start` and `End` |
| SUP (PGS) | none | One display set: its segments, without the 10-byte file prefix of each | `pts` from the file. No duration, the next set ends it |

- Times are in the file's own clock. The host adds the offset, as it does for HLS and remuxes. A `X-TIMESTAMP-MAP` line in WebVTT is ignored and reported.
- Text events are sorted by start time. Events with the same start keep their order in the file. ASS keeps the file position in `ReadOrder`.
- ASS fields are reordered into the Matroska order using the file's own `Format:` line.
- WebVTT settings and identifier use Matroska BlockAdditional ID 1: settings, line feed, identifier, line feed, in UTF-8. The entry is
  left out when both are empty. `NOTE` comments are left out as well.

### Seeking

A seek must also return what is **already on screen** at the target. With plain "next event after the time", a line that started 2 s
before the target would be missing.

- **Text:** starts with every event whose end is after the target, then continues in order. This works on forward-only sources too, because the
  text is in memory.
- **SUP:** starts at the last display set at or before the target that stands alone (epoch start or acquisition point), because later sets may
  reuse its pictures. If the search budget runs out first, it lands on an earlier one. It needs a seekable source with a known size.

### Reading

- **Text:** read whole at open, then no more requests. The default limits are 16 MiB per file and 200,000 events.
- **SUP:** these files can be large, so they are streamed. Open reads up to 64 KiB from the end to estimate the duration, if the source can seek
  and its size is known. A seek searches by bytes and looks for the next `PG` marker. By default it reads at most 16 MiB in 64 windows.
- Damaged cues are skipped with a diagnostic, so one bad line doesn't lose the file.

## Text encoding

WebVTT is always UTF-8. SRT and ASS files are often not.

1. A byte order mark decides (UTF-8, UTF-16 LE or BE).
2. Otherwise, if the whole file is valid UTF-8, it is UTF-8.
3. Otherwise the encoding the host named is used. The default is Windows-1252. A diagnostic names the encoding, so the host can offer a choice.

The host can name the Windows code pages 1252, 1251, 932, 936, 949, 950 and 65001. The engine doesn't guess between old encodings: guesses are
often wrong, and wrong text is worse than a menu entry. The conversion tables come from `encoding_rs`, which only the `srt` and `ass` features
pull in.

## Fonts

A font can come from three places:

1. **Matroska attachments**, through `attachments` and `read_attachment`.
2. **The ASS file itself**, in its `[Fonts]` section as encoded text. Each font appears in the same attachment list and is decoded only on request.
3. **Separate files or a server list.** This is the host's job.

`header_font_names` and `event_font_names` return the family names an ASS track uses, from its styles and from the `\fn` tags in its events. In C
this is `huitzil_ass_font_names`. The host can then fetch only those fonts. For a track in Matroska the styles come from the extradata at open, and names
used only by `\fn` appear as packets are read.

Matching a family name to a font file means reading the font's `name` table. The engine doesn't do that.

## Sources

- **WebVTT** has a public W3C specification.
- **SRT and ASS/SSA** have no official specification. The rules come from files written for this project, runs of the `ffmpeg` and `ffprobe` programs and the
  public Matroska subtitle mapping. No source code of a renderer, player or subtitle editor was used.
- **PGS** has no free specification. Splitting a `.sup` file needs only the segment prefix and types. [provenance.md](provenance.md) lists each
  fact used and where it comes from.

## Not supported

VobSub files (`.idx` and `.sub`), TTML, MicroDVD and other old text formats, conversion of SRT or WebVTT to ASS, and matching of font names to font files.
