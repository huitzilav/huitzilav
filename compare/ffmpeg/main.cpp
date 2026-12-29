// SPDX-License-Identifier: MPL-2.0
// HuitzilAV and FFmpeg in one program, each with its own network code. Nothing is decoded.
//
//   compare-ffmpeg play <url or file> <side> <start s> <watch s> [skip to s]...
//       Opens the film, waits for the first picture, plays in real time, then skips and plays again.
//   compare-ffmpeg full <file> <side>
//       Reads every packet as fast as possible.
//
// The side is huitzil, ffmpeg, or ffmpeg-keep (FFmpeg told to keep its connections open between requests).
// For questions about HuitzilAV alone there are huitzil-kept, huitzil-known and huitzil-late as well.
// The result is one line of JSON. README.md explains its fields.
#include <algorithm>
#include <chrono>
#include <cinttypes>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <ctime>
#include <fstream>
#include <memory>
#include <string>
#include <thread>
#include <vector>

extern "C" {
#include <libavformat/avformat.h>

// The library in engine/. The layout of PacketInfo is repeated in engine/src/lib.rs.
struct Engine;
struct PacketInfo {
    int64_t time_us; // only set for video
    uint64_t bytes;
    bool is_video;
    bool is_keyframe;
};
bool engine_watch_before(const char* url, bool keep_connections);
Engine* engine_open(const char* location, int64_t start_us, uint32_t pause_ms, bool through_c);
int engine_next(Engine* engine, PacketInfo* packet);
int engine_seek(Engine* engine, int64_t time_us);
void engine_close(Engine* engine);
}

namespace {

constexpr double BUFFER_AHEAD_MS = 500; // a packet is read this long before its picture is due
constexpr int64_t MICROSECONDS = 1'000'000;
constexpr uint32_t LATE_MS = 250; // what huitzil-late does in between, like setting up a screen

// ---- Clocks, memory and errors ----

double now_ms() {
    using namespace std::chrono;
    return duration<double, std::milli>(steady_clock::now().time_since_epoch()).count();
}

// Processor time of all threads of this program.
double cpu_ms() {
    timespec time;
    clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &time);
    return time.tv_sec * 1e3 + time.tv_nsec / 1e6;
}

// A value from /proc/self/status, in MiB: "VmRSS:" is the memory in use, "VmHWM:" the highest so far.
double memory_mib(const std::string& key) {
    std::ifstream status("/proc/self/status");
    for (std::string line; std::getline(status, line);)
        if (line.starts_with(key)) return std::atof(line.c_str() + key.size()) / 1024;
    return 0;
}

void sleep_ms(double ms) {
    std::this_thread::sleep_for(std::chrono::duration<double, std::milli>(ms));
}

[[noreturn]] void fail(const char* problem, int code = 0) {
    std::printf("{\"error\":\"%s, code %d\"}\n", problem, code);
    std::fflush(stdout);
    std::_Exit(1);
}

// ---- The two sides ----

class Reader {
public:
    virtual ~Reader() = default;
    // Returns false at the end of the film.
    virtual bool next(PacketInfo& packet) = 0;
    // Goes to the last keyframe at or before this time.
    virtual void seek(int64_t time_us) = 0;
};

class HuitzilReader : public Reader {
public:
    HuitzilReader(const std::string& location, int64_t start_us, uint32_t pause_ms = 0, bool through_c = false)
        : engine(engine_open(location.c_str(), start_us, pause_ms, through_c)) {
        if (!engine) fail("could not open the film");
    }
    ~HuitzilReader() override { engine_close(engine); }

    bool next(PacketInfo& packet) override {
        int result = engine_next(engine, &packet);
        if (result < 0) fail("could not read", result);
        return result == 1;
    }

    void seek(int64_t time_us) override {
        int result = engine_seek(engine, time_us);
        if (result < 0) fail("could not skip", result);
    }

private:
    Engine* engine;
};

class FfmpegReader : public Reader {
public:
    FfmpegReader(const std::string& location, bool keep_connections) {
        AVDictionary* options = nullptr;
        if (keep_connections) av_dict_set(&options, "multiple_requests", "1", 0);
        // The test server's certificate comes from a root that only the test knows.
        if (location.starts_with("https")) av_dict_set(&options, "tls_verify", "0", 0);
        int result = avformat_open_input(&format, location.c_str(), nullptr, &options);
        av_dict_free(&options);
        if (result < 0) fail("could not open the film", result);

        result = avformat_find_stream_info(format, nullptr);
        if (result < 0) fail("could not find the tracks", result);
        video_index = av_find_best_stream(format, AVMEDIA_TYPE_VIDEO, -1, -1, nullptr, 0);
        if (video_index < 0) fail("no video track", video_index);
        if (format->start_time != AV_NOPTS_VALUE) film_start_us = format->start_time;
        current = av_packet_alloc();
        if (!current) fail("no memory for a packet");
    }

    ~FfmpegReader() override {
        av_packet_free(&current);
        avformat_close_input(&format);
    }

    bool next(PacketInfo& packet) override {
        av_packet_unref(current);
        int result = av_read_frame(format, current);
        if (result == AVERROR_EOF) return false;
        if (result < 0) fail("could not read", result);

        packet.is_video = current->stream_index == video_index;
        packet.is_keyframe = (current->flags & AV_PKT_FLAG_KEY) != 0;
        packet.bytes = static_cast<uint64_t>(current->size);
        packet.time_us = packet.is_video ? video_time_us() : 0;
        return true;
    }

    void seek(int64_t time_us) override {
        int64_t ticks = av_rescale_q(time_us + film_start_us, AVRational{1, MICROSECONDS}, video_tick());
        int result = av_seek_frame(format, video_index, ticks, AVSEEK_FLAG_BACKWARD);
        if (result < 0) fail("could not skip", result);
    }

private:
    AVRational video_tick() const { return format->streams[video_index]->time_base; }

    int64_t video_time_us() const {
        int64_t ticks = current->pts != AV_NOPTS_VALUE ? current->pts : current->dts;
        return av_rescale_q(ticks, video_tick(), AVRational{1, MICROSECONDS}) - film_start_us;
    }

    AVFormatContext* format = nullptr;
    AVPacket* current = nullptr;
    int video_index = -1;
    int64_t film_start_us = 0;
};

std::unique_ptr<Reader> open_reader(const std::string& side, const std::string& location, int64_t start_us) {
    if (side == "huitzil-late") return std::make_unique<HuitzilReader>(location, start_us, LATE_MS);
    if (side == "huitzil" || side == "huitzil-kept" || side == "huitzil-known")
        return std::make_unique<HuitzilReader>(location, start_us);
    if (side == "huitzil-c") return std::make_unique<HuitzilReader>(location, start_us, 0, true);
    if (side == "ffmpeg") return std::make_unique<FfmpegReader>(location, false);
    if (side == "ffmpeg-keep") return std::make_unique<FfmpegReader>(location, true);
    fail("unknown side");
}

// ---- Measurements ----

// Reads up to the next video keyframe, the first packet a decoder can show, and returns its time.
int64_t read_to_keyframe(Reader& reader) {
    PacketInfo packet;
    do {
        if (!reader.next(packet)) fail("the film ended before a keyframe");
    } while (!packet.is_video || !packet.is_keyframe);
    return packet.time_us;
}

struct Playback {
    double one_second_ms = 0; // until the picture one second after the first one was read
    double late_ms = 0;       // the furthest that a picture came after it was due
};

// Reads video in real time, half a second ahead of the picture that would be on the screen.
Playback play(Reader& reader, int64_t from_us, int64_t watch_us) {
    Playback result;
    double started = now_ms();
    PacketInfo packet;
    while (reader.next(packet)) {
        if (!packet.is_video) continue;
        if (packet.time_us > from_us + watch_us) break;
        double now = now_ms();
        double due = started + (packet.time_us - from_us) / 1e3;
        if (result.one_second_ms == 0 && packet.time_us >= from_us + MICROSECONDS)
            result.one_second_ms = now - started;
        double early = due - now;
        if (early > BUFFER_AHEAD_MS)
            sleep_ms(early - BUFFER_AHEAD_MS);
        else
            result.late_ms = std::max(result.late_ms, -early);
    }
    return result;
}

// Prints a list as JSON.
std::string json_list(const std::vector<double>& values, int decimals) {
    std::string text = "[";
    for (double value : values) {
        char number[64];
        std::snprintf(number, sizeof number, "%s%.*f", text.size() > 1 ? "," : "", decimals, value);
        text += number;
    }
    return text + "]";
}

void measure_play(const std::string& location, const std::string& side, int64_t start_us, int64_t watch_us,
                  const std::vector<int64_t>& skips_us) {
    if (side == "huitzil-kept" || side == "huitzil-known") {
        if (!engine_watch_before(location.c_str(), side == "huitzil-kept")) fail("could not watch a film before");
    }
    double memory_before = memory_mib("VmRSS:");
    double started = now_ms(), cpu_before = cpu_ms();

    auto reader = open_reader(side, location, start_us);
    double open_ms = now_ms() - started;
    if (start_us > 0) reader->seek(start_us);
    int64_t position_us = read_to_keyframe(*reader);
    double first_ms = now_ms() - started;
    double first_cpu_ms = cpu_ms() - cpu_before;
    double first_memory = memory_mib("VmHWM:") - memory_before;
    int64_t landed_us = position_us;

    double play_cpu_before = cpu_ms();
    Playback playback = play(*reader, position_us, watch_us);
    double play_cpu_ms = cpu_ms() - play_cpu_before;
    double one_second_ms = playback.one_second_ms > 0 ? first_ms + playback.one_second_ms : 0;
    double late_ms = playback.late_ms;

    std::vector<double> skips_ms, skips_landed_ms;
    for (int64_t target_us : skips_us) {
        double skip_started = now_ms();
        reader->seek(target_us);
        position_us = read_to_keyframe(*reader);
        skips_ms.push_back(now_ms() - skip_started);
        skips_landed_ms.push_back(static_cast<double>(position_us / 1000));

        play_cpu_before = cpu_ms();
        late_ms = std::max(late_ms, play(*reader, position_us, watch_us).late_ms);
        play_cpu_ms += cpu_ms() - play_cpu_before;
    }

    std::printf("{\"open_ms\":%.1f,\"first_ms\":%.1f,\"first_cpu_ms\":%.1f,\"first_memory_mib\":%.1f,"
                "\"landed_ms\":%" PRId64 ",\"one_second_ms\":%.1f,\"skips_ms\":%s,\"skips_landed_ms\":%s,"
                "\"late_ms\":%.0f,\"play_cpu_ms\":%.1f,\"peak_memory_mib\":%.1f,\"ffmpeg_version\":\"%s\"}\n",
                open_ms, first_ms, first_cpu_ms, first_memory, landed_us / 1000, one_second_ms,
                json_list(skips_ms, 1).c_str(), json_list(skips_landed_ms, 0).c_str(), late_ms, play_cpu_ms,
                memory_mib("VmHWM:") - memory_before, av_version_info());
    std::fflush(stdout);
}

void measure_full(const std::string& location, const std::string& side) {
    double memory_before = memory_mib("VmRSS:");
    double started = now_ms(), cpu_before = cpu_ms();

    auto reader = open_reader(side, location, 0);
    uint64_t packets = 0, bytes = 0;
    for (PacketInfo packet; reader->next(packet);) {
        packets++;
        bytes += packet.bytes;
    }

    double wall_ms = now_ms() - started, used_cpu_ms = cpu_ms() - cpu_before;
    std::printf("{\"wall_ms\":%.1f,\"cpu_ms\":%.1f,\"packets\":%" PRIu64 ",\"bytes\":%" PRIu64
                ",\"peak_memory_mib\":%.1f,\"ffmpeg_version\":\"%s\"}\n",
                wall_ms, used_cpu_ms, packets, bytes, memory_mib("VmHWM:") - memory_before, av_version_info());
    std::fflush(stdout);
}

int64_t seconds_to_us(const std::string& seconds) {
    return static_cast<int64_t>(std::stod(seconds) * MICROSECONDS);
}

} // namespace

int main(int argc, char** argv) {
    std::vector<std::string> arguments(argv + 1, argv + argc);
    bool is_play = arguments.size() >= 5 && arguments[0] == "play";
    bool is_full = arguments.size() == 3 && arguments[0] == "full";
    if (!is_play && !is_full) {
        std::fprintf(stderr, "usage: compare-ffmpeg play <url or file> <side> <start s> <watch s> [skip to s]...\n"
                             "       compare-ffmpeg full <file> <side>\n");
        return 2;
    }

    av_log_set_level(AV_LOG_QUIET);
    avformat_network_init();
    if (is_full) {
        measure_full(arguments[1], arguments[2]);
        return 0;
    }
    std::vector<int64_t> skips_us;
    for (size_t i = 5; i < arguments.size(); i++) skips_us.push_back(seconds_to_us(arguments[i]));
    measure_play(arguments[1], arguments[2], seconds_to_us(arguments[3]), seconds_to_us(arguments[4]), skips_us);
}
