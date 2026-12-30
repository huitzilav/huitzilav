# Subtitles that are images

`huitzil-subtitles` turns packets into images to lay over the film. This page has the rules for the crate as a whole and for PGS and DVD. Where the facts about these two
formats come from is in [provenance.md](../provenance.md#image-subtitles). Tests are in the crate's `src/tests.rs`, `src/pgs_tests.rs` and `src/dvd_tests.rs`.

## All formats

| ID | Source | Behaviour and reason | Test |
|---|---|---|---|
| IMG-D01 | Own choice | Up to 32 MiB or 65,536 packets wait undecoded. More are refused with `Full` until some have been shown. A single packet always fits. | limits_what_waits |
| IMG-D02 | Own choice | Packets wait in the order of their start and are read when it comes. If several are due at once, all are read that the picture depends on, because later ones build on them, but only the last picture is drawn. Between two changes no work is done. | waits_until_due, catches_up |
| IMG-D03 | Own choice | Images are cut to the part that isn't transparent. DVDs often declare the whole picture for two lines of text. | trims_transparent_edges |
| IMG-D04 | H.273 table 4 | YCbCr is video range. The result is RGB in 8 bits, multiplied by alpha. Primaries and brightness are left alone. | colours |
| IMG-D05 | Own choice | A damaged packet is reported once and clears the screen, so that an old subtitle doesn't stay. It isn't reported again when the time goes back and passes it once more. | damage_and_reset_clear_the_screen, damage_is_reported_once |
| IMG-D06 | Own choice | A canvas of up to 720x576 is stretched over the film's picture, because neither has square pixels. A larger one gets the width of the film and is centred, so subtitles in the black bars of a cropped film end up below its picture. | places_the_canvas |
| IMG-D07 | Own choice | The time can go back. The picture is then the one that belongs there, also if a line, a word or a fade has come and gone since. For this the packets of `push` stay for a while after they were read: up to 4 MiB or 4,096 packets, and at least those of the picture before, however large. Reading them again begins at the last packet that stands alone (PGS-D09), or for captions at a saved state, one for every 256 packets. An image that looks the same as before keeps its allocation, so a small step back costs no new upload. A packet that comes late takes its place before those that were read already. | draw_replays_when_time_goes_back, late_clock_shows_what_was_there, words_are_hidden_again_when_time_goes_back, steps_go_back, large_packet_is_kept_for_a_step_back, small_steps_back_cost_nothing, late_packets_keep_their_order, any_way_leads_to_the_same_picture, any_way_leads_to_the_same_lines |
| IMG-D08 | Own choice | A reset forgets the packets of `push`, because the app sends them again after a seek. A whole `.sup` or VobSub file and the lines in the header of an ASS track come only once, so they stay. | whole_sup_survives_reset_and_jumps, header_lines_survive_reset |

## PGS

| ID | Source | Behaviour and reason | Test |
|---|---|---|---|
| PGS-D01 | [1], SUB-D19 | A packet is a display set: segments with type, size and data. Unknown types are skipped, and so are windows: an object is drawn whole, even if it is larger than its window, because edited files often have windows that no longer fit (own choice). A segment that is cut off makes the packet damaged, but bytes behind the end segment that aren't a whole segment don't count. | shows_and_clears, window_does_not_clip, damaged_segments |
| PGS-D02 | [1], [2] | An epoch start forgets all palettes and objects. Other sets build on them, and objects or palettes that aren't there (after a seek) are left out without an error. | keeps_state_within_an_epoch, waits_for_a_complete_set |
| PGS-D03 | [2], black box | Flag `0x80` of a placed object means that a cropped part follows, `0x40` that the object is forced. [1] says that `0x40` is for cropping, but `ffmpeg` only finds a second object after the eight bytes of the first one's cropping if the flag is `0x80`, and shows an object with `-forced_subs_only 1` if it is `0x40`. The cropped part is put at the object's place, as in the scrolling and wiping examples of [2]. | crops_and_forces |
| PGS-D04 | [1], black box | Palette entries that a set doesn't mention stay as they were, and are transparent at first. | keeps_state_within_an_epoch |
| PGS-D05 | [1] | Objects can come in several parts. Only the first one has the size. A part of another object in between makes the packet damaged. | joins_the_parts_of_an_object |
| PGS-D06 | Own choice | At most 16 MiB of compressed objects per epoch, and pictures with at most two times 3840x2160 pixels in total. Images beyond that are left out. | limits |
| PGS-D07 | [1] | Lines that end early are transparent from there on, what is too much is left out, and lines may be missing. | runs |
| PGS-D08 | [3], black box | A set stays until the next one, whatever duration the container gives. Up to 576 lines the matrix is that of BT.601, above that of BT.709. | shows_and_clears |
| PGS-D09 | [2], IMG-D07 | Reading can begin at an epoch start, or at an acquisition point that brings its palette and objects along or shows nothing. A set that lacks them builds on earlier ones, whatever it calls itself. | whole_sup_survives_reset_and_jumps, keeps_state_within_an_epoch |

## DVD

| ID | Source | Behaviour and reason | Test |
|---|---|---|---|
| DVD-D01 | Matroska subtitle page | The settings are the lines `size` and `palette` of an `.idx` file. Others are ignored. | shows_and_stops |
| DVD-D02 | [4], [5] | Control sequences take effect after their delay in units of 1024/90000 seconds, so colours and transparency can change while a subtitle is shown. | changes_over_time |
| DVD-D03 | [4], [5] | Lines alternate between two fields. A run of length zero fills the line, and each line starts at a whole byte. Past the end of the data everything counts as zero. | shows_and_stops, runs |
| DVD-D04 | Own choice | Without a palette the letters are white, their edge is black and what is in between is grey. Without a size the picture is 720x480, or 720x576 as soon as a line below 480 was used. | without_settings |
| DVD-D05 | [4], [5] | Command 7 gives parts of lines other colours and transparency, as karaoke does. | chg_colcon_karaoke_wipe |
| DVD-D06 | Own choice | An area can have at most 1920x1088 pixels. | damage |
| DVD-D07 | Own choice | A subtitle ends with its stop command or with the packet's duration, whichever is first. With neither it stays until the next one. | ends_with_the_packet |
| DVD-D08 | Black box | A packet that is shorter than it says continues in the next one, within a second. Files copied from a disc by `ffmpeg` have such packets, sometimes with a slightly later time. | joins_split_packets |
| DVD-D09 | [4] | A forced start marks the image as forced. | changes_over_time |
| DVD-D10 | [3], own choice | Of a VobSub pair, each `timestamp` line names the place in the `.sub` file where the search for its packet starts. It goes on up to the next place of the same language, but at most over 32 streams of 33 packs with 2048 bytes. All cues together may read four times the size of the file plus 64 KiB, and what is left then is left out. | work_is_limited |

The numbers are those of the sources in [provenance.md](../provenance.md#image-subtitles).

## Compared with FFmpeg

On 28 December 2026 the pictures were compared with those of FFmpeg 9.1, over grey and pixel by pixel. For PGS it was three films (31 subtitles, largest difference 1 of 255), for DVD ten test files.
FFmpeg shows fades with the values of their first step only, and leaves out a subtitle without a stop command.
