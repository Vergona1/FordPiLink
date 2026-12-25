package org.fordpilink.location;

import java.util.ArrayList;
import java.util.Collections;
import java.util.HashMap;
import java.util.List;
import java.util.Map;

/**
 * The lines of the newest guidance notification of each app. Android tells
 * about a new notification, but not about a silent update and not about its
 * end. So the lines count for a short time only: no answer is better than a
 * turn that has passed.
 */
final class Guidance {
    static final long MAX_AGE_MS = 15000;
    private static final int MAX_LINES = 20;

    private static final class Entry {
        final List<String> lines;
        final long atMs;

        Entry(List<String> lines, long atMs) {
            this.lines = lines;
            this.atMs = atMs;
        }
    }

    private final Map<String, Entry> entries = new HashMap<String, Entry>();

    /** Takes the texts of a notification; null, empty and repeated ones are left out. */
    synchronized void put(String app, List<CharSequence> texts, long nowMs) {
        List<String> lines = new ArrayList<String>();
        for (CharSequence text : texts) {
            if (text == null) {
                continue;
            }
            for (String part : text.toString().split("\n")) {
                String line = part.trim();
                if (!line.isEmpty() && line.length() <= Node.MAX_TEXT
                        && lines.size() < MAX_LINES && !lines.contains(line)) {
                    lines.add(line);
                }
            }
        }
        entries.put(app, new Entry(lines, nowMs));
    }

    /** Empty when nothing recent is known. */
    synchronized List<String> lines(String app, long nowMs) {
        Entry entry = entries.get(app);
        if (entry == null || nowMs - entry.atMs > MAX_AGE_MS) {
            entries.remove(app);
            return Collections.emptyList();
        }
        return entry.lines;
    }
}
