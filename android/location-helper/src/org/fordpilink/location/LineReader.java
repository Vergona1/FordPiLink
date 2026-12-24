package org.fordpilink.location;

import java.io.IOException;
import java.io.InputStream;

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
    private final byte[] line = new byte[MAX_LINE];
    private int lineLength;
    private boolean tooLong;

    LineReader(InputStream in) {
        this.in = in;
    }

    /**
     * The next line without its ending, or null at the end of the stream. Lines
     * over {@link #MAX_LINE} bytes are skipped. After an exception from the
     * stream the call can be repeated and continues where it stopped.
     */
    String readLine() throws IOException {
        while (true) {
            while (chunkPos < chunkEnd) {
                byte b = chunk[chunkPos++];
                if (b != '\n') {
                    if (lineLength < MAX_LINE) {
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
