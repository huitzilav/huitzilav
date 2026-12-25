// SPDX-License-Identifier: MPL-2.0
package dev.mediabench;

import java.nio.ByteBuffer;

final class Native {
    static { System.loadLibrary("mb"); }
    static native long open(String where, int mode, int bufferMib);
    static native int trackCount(long h);
    static native int trackKind(long h, int t);
    static native int trackCodec(long h, int t);
    static native void enable(long h, int t, boolean on);
    static native int seek(long h, long us);
    static native int read(long h, ByteBuffer to, long[] meta);
    static native void close(long h);
    static native long cpuNs();
    static native void dropCache(String where);
    static native long hash(ByteBuffer b, int n, long h);
    static native void resetPeak();
}
