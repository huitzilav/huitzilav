// SPDX-License-Identifier: MPL-2.0
package dev.mediabench;

import android.app.Activity;
import android.content.Intent;
import android.os.Bundle;
import android.os.Debug;
import android.os.HandlerThread;
import android.os.Handler;
import android.view.WindowManager;
import java.io.File;
import java.io.FileOutputStream;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.file.Files;
import java.nio.file.Paths;
import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

/** Runs one measurement per process and writes one JSON object to out.json in the app's external folder. */
public final class Main extends Activity {
    final ByteBuffer buf = ByteBuffer.allocateDirect(16 << 20);
    final long[] meta = new long[3];

    @Override protected void onCreate(Bundle b) {
        super.onCreate(b);
        setShowWhenLocked(true);
        setTurnScreenOn(true);
        getWindow().addFlags(WindowManager.LayoutParams.FLAG_KEEP_SCREEN_ON);
        Intent i = getIntent();
        HandlerThread t = new HandlerThread("bench");
        t.start();
        new Handler(t.getLooper()).postDelayed(() -> run(i), 700);
    }

    void run(Intent i) {
        JSONObject o = new JSONObject();
        try {
            o.put("arm", i.getStringExtra("arm")).put("op", i.getStringExtra("op"));
            measure(i, o);
            if (Film.factoryUsed > 0) o.put("factory", Film.factoryUsed);
        } catch (Throwable e) {
            try { o.put("error", e.toString()); } catch (JSONException x) { throw new RuntimeException(x); }
        }
        File dir = getExternalFilesDir(null), tmp = new File(dir, "out.tmp");
        try (FileOutputStream f = new FileOutputStream(tmp)) { f.write(o.toString().getBytes()); } catch (IOException e) { throw new RuntimeException(e); }
        if (!tmp.renameTo(new File(dir, "out.json"))) throw new RuntimeException("rename");
        runOnUiThread(this::finish);
    }

    static double ms(long ns) { return Math.round(ns / 1e4) / 100.0; }

    /** Opens, selects every audio and video track, returns the video track. */
    int open(Film f, String where) throws IOException {
        f.open(where);
        int video = -1;
        for (int t = 0; t < f.tracks(); t++) {
            String m = f.mime(t);
            if (m.startsWith("video/") && video < 0) video = t;
            if (m.startsWith("video/") || m.startsWith("audio/")) f.select(t);
        }
        return video;
    }

    /** Reads until the first packet of the track. Returns its time. */
    long first(Film f, int video) {
        while (true) {
            int n = f.read(buf, meta);
            if (n < 0) throw new IllegalStateException("end before a video packet");
            if (meta[1] == video) return meta[0];
        }
    }

    void measure(Intent i, JSONObject o) throws Exception {
        String arm = i.getStringExtra("arm"), op = i.getStringExtra("op"), where = i.getStringExtra("where"), warm = i.getStringExtra("warm");
        int runs = i.getIntExtra("runs", 1), buffer = i.getIntExtra("buffer", 32), pause = i.getIntExtra("pause", 200);
        boolean cold = i.getBooleanExtra("cold", false);
        long limit = i.getIntExtra("mib", 0) * (1L << 20);
        Native.cpuNs();
        if (warm != null) {
            // Loads the classes and touches every step once, on another file.
            for (int k = 0; k < 3; k++) { Film f = Film.of(arm, this, buffer); int v = open(f, warm); first(f, v); f.seek(5_000_000); first(f, v); f.close(); }
        }
        switch (op) {
            case "open": {
                JSONArray tracks = new JSONArray(), first = new JSONArray(), cpu = new JSONArray(), closing = new JSONArray();
                for (int k = 0; k < runs; k++) {
                    if (cold) Native.dropCache(where);
                    long c0 = Native.cpuNs(), t0 = System.nanoTime();
                    Film f = Film.of(arm, this, buffer);
                    int v = open(f, where);
                    long t1 = System.nanoTime();
                    first(f, v);
                    long t2 = System.nanoTime(), c2 = Native.cpuNs();
                    f.close();
                    tracks.put(ms(t1 - t0)); first.put(ms(t2 - t0)); cpu.put(ms(c2 - c0)); closing.put(ms(System.nanoTime() - t2));
                    Thread.sleep(pause);
                }
                o.put("tracks_ms", tracks).put("first_ms", first).put("cpu_ms", cpu).put("close_ms", closing);
                break;
            }
            case "seek": {
                JSONArray took = new JSONArray(), landed = new JSONArray(), cpu = new JSONArray();
                Film f = Film.of(arm, this, buffer);
                long t0 = System.nanoTime();
                int v = open(f, where);
                first(f, v);
                o.put("open_ms", ms(System.nanoTime() - t0));
                Thread.sleep(pause);
                for (String s : i.getStringExtra("at").split(",")) {
                    if (cold) Native.dropCache(where);
                    long c0 = Native.cpuNs(), t1 = System.nanoTime();
                    f.seek(Long.parseLong(s) * 1000);
                    long at = first(f, v);
                    long t2 = System.nanoTime();
                    took.put(ms(t2 - t1)); cpu.put(ms(Native.cpuNs() - c0)); landed.put(at / 1000);
                    // A little normal reading, as in playback.
                    for (int n = 0; n < 200 && f.read(buf, meta) >= 0; n++) { }
                    Thread.sleep(pause);
                }
                f.close();
                o.put("seek_ms", took).put("cpu_ms", cpu).put("landed_ms", landed);
                break;
            }
            case "read": {
                boolean hash = i.getBooleanExtra("hash", false);
                JSONArray wall = new JSONArray(), cpu = new JSONArray();
                for (int k = 0; k < runs; k++) {
                    long[] packets = new long[32], bytes = new long[32], sums = new long[32], times = new long[32], keys = new long[32];
                    Film f = Film.of(arm, this, buffer);
                    int v = open(f, where);
                    first(f, v);
                    f.seek(0);
                    long c0 = Native.cpuNs(), t0 = System.nanoTime(), total = 0;
                    int n;
                    while ((n = f.read(buf, meta)) >= 0) {
                        int t = (int) meta[1];
                        packets[t]++; bytes[t] += n; total += n; keys[t] += meta[2];
                        if (hash) { sums[t] = Native.hash(buf, n, sums[t]); times[t] = times[t] * 31 + meta[0]; }
                        if (limit > 0 && total >= limit) break;
                    }
                    long t1 = System.nanoTime(), c1 = Native.cpuNs();
                    wall.put(ms(t1 - t0)); cpu.put(ms(c1 - c0));
                    if (k == 0) {
                        JSONArray per = new JSONArray();
                        for (int t = 0; t < f.tracks(); t++) per.put(f.mime(t) + " packets=" + packets[t] + " bytes=" + bytes[t] + " keys=" + keys[t] + (hash ? " data=" + Long.toHexString(sums[t]) + " times=" + Long.toHexString(times[t]) : ""));
                        o.put("tracks", per).put("bytes", total);
                    }
                    f.close();
                    Thread.sleep(pause);
                }
                o.put("wall_ms", wall).put("cpu_ms", cpu);
                break;
            }
            case "list": {
                // Every packet as "track time size key hash", into its own file: after open, or after a seek.
                Film f = Film.of(arm, this, buffer);
                open(f, where);
                String at = i.getStringExtra("at");
                if (at != null) f.seek(Long.parseLong(at) * 1000);
                int n, count = 0;
                try (java.io.PrintWriter w = new java.io.PrintWriter(new java.io.BufferedWriter(new java.io.FileWriter(new File(getExternalFilesDir(null), "list.txt"))))) {
                    while ((n = f.read(buf, meta)) >= 0 && count++ < runs) w.println(meta[1] + " " + meta[0] + " " + n + " " + meta[2] + " " + Long.toHexString(Native.hash(buf, n, 0)));
                }
                f.close();
                o.put("packets", count);
                break;
            }
            case "mem": {
                long[] before = memory();
                Native.resetPeak();
                Film f = Film.of(arm, this, buffer);
                int v = open(f, where);
                first(f, v);
                long[] opened = memory();
                long total = 0;
                int n;
                while (total < limit && (n = f.read(buf, meta)) >= 0) total += n;
                long[] playing = memory();
                o.put("before", new JSONArray(before)).put("opened", new JSONArray(opened)).put("playing", new JSONArray(playing));
                f.close();
                break;
            }
            default: throw new IllegalArgumentException(op);
        }
    }

    /** KiB: Java heap in use after a collection, native heap in use, PSS, highest RSS since the reset. */
    static long[] memory() throws Exception {
        for (int k = 0; k < 3; k++) { System.gc(); System.runFinalization(); Thread.sleep(100); }
        Runtime r = Runtime.getRuntime();
        long peak = 0;
        for (String l : Files.readAllLines(Paths.get("/proc/self/status"))) if (l.startsWith("VmHWM")) peak = Long.parseLong(l.replaceAll("\\D", ""));
        return new long[] {(r.totalMemory() - r.freeMemory()) >> 10, Debug.getNativeHeapAllocatedSize() >> 10, Debug.getPss(), peak};
    }
}
