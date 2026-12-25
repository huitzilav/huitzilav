// SPDX-License-Identifier: MPL-2.0
package dev.mediabench;

import android.content.Context;
import android.media.MediaExtractor;
import android.media.MediaFormat;
import android.net.Uri;
import android.net.http.HttpEngine;
import androidx.media3.datasource.DataSource;
import androidx.media3.datasource.HttpEngineDataSource;
import androidx.media3.datasource.okhttp.OkHttpDataSource;
import androidx.media3.extractor.DefaultExtractorsFactory;
import androidx.media3.inspector.MediaExtractorCompat;
import java.io.IOException;
import java.nio.ByteBuffer;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import okhttp3.OkHttpClient;

/** One opened film. The three readers offer the same few calls, so one loop measures all. */
abstract class Film {
    abstract void open(String where) throws IOException;
    abstract int tracks();
    abstract String mime(int t);
    abstract void select(int t);
    /** The size or -1 at the end. meta: time in us, track, keyframe. */
    abstract int read(ByteBuffer to, long[] meta);
    abstract void seek(long us);
    abstract void close();

    static Film of(String arm, Context c, int bufferMib) {
        switch (arm) {
            case "media3": return new Media3(c);
            case "media3-okhttp": return new Media3(new OkHttpDataSource.Factory(ok()));
            case "media3-engine": return new Media3(new HttpEngineDataSource.Factory(httpEngine(c), POOL));
            case "platform": return new Platform();
            case "engine": return new Engine(0, bufferMib);
            case "engine-own": return new Engine(1, bufferMib);
            case "engine-hints": return new Engine(2, bufferMib);
            default: throw new IllegalArgumentException(arm);
        }
    }

    // One client per process, as in an app, so connections can be reused.
    static final ExecutorService POOL = Executors.newFixedThreadPool(4);
    static OkHttpClient ok;
    static OkHttpClient ok() { if (ok == null) ok = new OkHttpClient(); return ok; }
    static HttpEngine engine;
    static HttpEngine httpEngine(Context c) { if (engine == null) engine = new HttpEngine.Builder(c).build(); return engine; }
    static int factoryUsed;

    static final class Media3 extends Film {
        final MediaExtractorCompat x;
        final boolean own;
        Media3(Context c) { x = new MediaExtractorCompat(c); own = false; }
        Media3(DataSource.Factory f) { x = new MediaExtractorCompat(new DefaultExtractorsFactory(), () -> { factoryUsed++; return f.createDataSource(); }); own = true; }
        void open(String where) throws IOException { if (own) x.setDataSource(Uri.parse(where), 0); else x.setDataSource(where); }
        int tracks() { return x.getTrackCount(); }
        String mime(int t) { return x.getTrackFormat(t).getString(MediaFormat.KEY_MIME); }
        void select(int t) { x.selectTrack(t); }
        int read(ByteBuffer to, long[] meta) {
            to.clear();
            int n = x.readSampleData(to, 0);
            if (n < 0) return -1;
            meta[0] = x.getSampleTime();
            meta[1] = x.getSampleTrackIndex();
            meta[2] = x.getSampleFlags() & 1;
            x.advance();
            return n;
        }
        void seek(long us) { x.seekTo(us, MediaExtractorCompat.SEEK_TO_PREVIOUS_SYNC); }
        void close() { x.release(); }
    }

    static final class Platform extends Film {
        final MediaExtractor x = new MediaExtractor();
        void open(String where) throws IOException { x.setDataSource(where); }
        int tracks() { return x.getTrackCount(); }
        String mime(int t) { return x.getTrackFormat(t).getString(MediaFormat.KEY_MIME); }
        void select(int t) { x.selectTrack(t); }
        int read(ByteBuffer to, long[] meta) {
            to.clear();
            int n = x.readSampleData(to, 0);
            if (n < 0) return -1;
            meta[0] = x.getSampleTime();
            meta[1] = x.getSampleTrackIndex();
            meta[2] = x.getSampleFlags() & 1;
            x.advance();
            return n;
        }
        void seek(long us) { x.seekTo(us, MediaExtractor.SEEK_TO_PREVIOUS_SYNC); }
        void close() { x.release(); }
    }

    static final class Engine extends Film {
        final int mode, buffer;
        long h;
        Engine(int mode, int buffer) { this.mode = mode; this.buffer = buffer; }
        void open(String where) throws IOException {
            h = Native.open(where, mode, buffer);
            if (h == 0) throw new IOException("engine open failed");
            for (int t = 0; t < tracks(); t++) Native.enable(h, t, false);
        }
        int tracks() { return Native.trackCount(h); }
        String mime(int t) {
            int k = Native.trackKind(h, t);
            return (k == 1 ? "video/" : k == 2 ? "audio/" : "other/") + "codec" + Native.trackCodec(h, t);
        }
        void select(int t) { Native.enable(h, t, true); }
        int read(ByteBuffer to, long[] meta) {
            int n = Native.read(h, to, meta);
            if (n < -1) throw new IllegalStateException("engine read " + n);
            return n;
        }
        void seek(long us) { int r = Native.seek(h, us); if (r != 0) throw new IllegalStateException("engine seek " + r); }
        void close() { Native.close(h); h = 0; }
    }
}
