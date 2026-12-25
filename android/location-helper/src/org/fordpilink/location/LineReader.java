package org.fordpilink.location;

import java.io.IOException;
import java.io.InputStream;
import java.util.Arrays;

/**
 * Splits a stream into lines. Unlike {@link java.io.BufferedReader} it keeps a
 * partial line when the stream throws a read timeout, and it bounds memory.
 */
final class LineReader {
    static final int MAX_LINE = 16 * 1024;

    private final InputStream in;
    private final byte[] chunk = new byte[4096];
    private int chunkPos;
    private int chunkEnd;
    private final int maxLine;
    private byte[] line = new byte[4096];
    private int lineLength;
    private boolean tooLong;

    LineReader(InputStream in) {
        this(in, MAX_LINE);
    }

    /** For lines of up to {@code maxLine} bytes; memory is taken as needed. */
    LineReader(InputStream in, int maxLine) {
        this.in = in;
        this.maxLine = maxLine;
    }

    /**
     * The next line without its ending, or null at the end of the stream. Lines
     * over the limit are skipped. After an exception from the
     * stream the call can be repeated and continues where it stopped.
     */
    String readLine() throws IOException {
        while (true) {
            while (chunkPos < chunkEnd) {
                byte b = chunk[chunkPos++];
                if (b != '\n') {
                    if (lineLength < maxLine) {
                        if (lineLength == line.length) {
                            line = Arrays.copyOf(line, Math.min(2 * lineLength, maxLine));
                        }
                        line[lineLength++] = b;
                    } else {
                        tooLong = true;
                    }
                    continue;
                }
                int length = lineLength;
                boolean skip = tooLong;
                lineLength = 0;
                tooLong = false;
                if (skip) {
                    continue;
                }
                if (length > 0 && line[length - 1] == '\r') {
                    length--;
                }
                return new String(line, 0, length, "UTF-8");
            }
            chunkPos = 0;
            chunkEnd = 0;
            int read = in.read(chunk);
            if (read < 0) {
                return null;
            }
            chunkEnd = read;
        }
    }
}
