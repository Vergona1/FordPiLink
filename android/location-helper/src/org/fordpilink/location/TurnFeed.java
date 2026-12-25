package org.fordpilink.location;

import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.Iterator;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;
import java.util.Set;

/**
 * Tells the daemon what the notifications of Waze and Google Maps show, while
 * the daemon has asked for it. Has no Android dependency; {@link TurnListener}
 * brings the notifications and the {@link ControlClient} sends the lines, on a
 * thread that never waits for a screen. The wish ends with the connection it
 * came on.
 *
 * <p>Of each notification only the newest state waits to be sent, so a slow
 * link gets fewer reports, not older ones.
 */
final class TurnFeed implements ControlClient.News {
    /** One notification. */
    interface Notice {
        String app();

        /** Android's name for it: the same for each update. */
        String key();

        /** Time since it was posted; negative when the clock was changed. */
        long ageMs();

        /** Reads what it shows. Called for the two apps only. */
        TurnReport read();
    }

    /** The listener, while Android lets it read notifications. */
    interface Source {
        /** Asks for a call of {@link #all} soon. */
        void readAll();
    }

    /** Said for an age that is not known: too old for any use. */
    static final long UNKNOWN_AGE_MS = 3600000;

    private static final class Pending {
        final String start;
        final long ageMs;
        final long atNs = System.nanoTime();

        Pending(String start, long ageMs) {
            this.start = start;
            this.ageMs = ageMs;
        }
    }

    /** What waits to be sent, by notification; the oldest first. */
    private final Map<String, Pending> pending = new LinkedHashMap<String, Pending>();
    /** The notifications the daemon was or will be told of, each with its app. */
    private final Map<String, String> known = new HashMap<String, String>();
    private Source source;
    /** The connection to the daemon, null without one. */
    private Object connection;
    private boolean wanted;
    private boolean tellSource;

    /** The listener came, or went (null). */
    void setSource(Source now) {
        boolean ask;
        synchronized (this) {
            source = now;
            if (now == null) {
                // Nobody tells their end any more.
                forget();
            }
            tellSource = wanted;
            ask = wanted && now != null;
            notifyAll();
        }
        if (ask) {
            now.readAll();
        }
    }

    /** The daemon wants reports, or no more. Without a connection nobody wants any. */
    void follow(boolean on) {
        Source ask;
        synchronized (this) {
            wanted = on && connection != null;
            forget();
            tellSource = wanted;
            ask = wanted ? source : null;
            notifyAll();
        }
        if (ask != null) {
            ask.readAll();
        }
    }

    /** Everything that is shown now; what is not among it has ended. */
    void all(List<? extends Notice> notices) {
        Set<String> there = new HashSet<String>();
        for (Notice notice : notices) {
            if (ScreenControl.isAllowed(notice.app())) {
                there.add(notice.key());
            }
        }
        List<String> ended;
        synchronized (this) {
            ended = new ArrayList<String>(known.keySet());
        }
        ended.removeAll(there);
        for (String key : ended) {
            end(key);
        }
        for (Notice notice : notices) {
            posted(notice);
        }
    }

    /** A new or changed notification. Those of other apps are not looked at. */
    void posted(Notice notice) {
        String app = notice.app();
        if (!ScreenControl.isAllowed(app) || !isWanted()) {
            return;
        }
        String key = notice.key();
        long age = notice.ageMs();
        Pending next = new Pending(start(app, key) + notice.read().json(),
                age < 0 ? UNKNOWN_AGE_MS : Math.min(age, UNKNOWN_AGE_MS));
        synchronized (this) {
            // The daemon may have lost interest during the reading.
            if (wanted) {
                known.put(key, app);
                pending.put(key, next);
                notifyAll();
            }
        }
    }

    /** A notification is gone. */
    void removed(String app, String key) {
        if (ScreenControl.isAllowed(app)) {
            end(key);
        }
    }

    private synchronized void end(String key) {
        String app = known.remove(key);
        if (app != null) {
            pending.put(key, new Pending(start(app, key) + ",\"gone\":true", 0));
            notifyAll();
        }
    }

    private synchronized boolean isWanted() {
        return wanted;
    }

    /** Call with the lock held. */
    private void forget() {
        pending.clear();
        known.clear();
    }

    private static String start(String app, String key) {
        return "\"app\":\"" + app + "\",\"key\":\"" + TurnReport.hash(key) + "\"";
    }

    /** A new connection: its daemon has not asked for anything yet. */
    @Override
    public synchronized void begin(Object now) {
        connection = now;
        follow(false);
    }

    /** Nothing is read any more, and what waits is dropped. */
    @Override
    public synchronized void end(Object old) {
        if (connection == old) {
            connection = null;
            follow(false);
        }
    }

    /**
     * The next line, waiting for one. It says first whether notifications can
     * be read; a no also ends all that was told before.
     */
    @Override
    public synchronized String next(Object asking) throws InterruptedException {
        while (connection == asking && !tellSource && pending.isEmpty()) {
            wait();
        }
        if (connection != asking) {
            return null;
        }
        if (tellSource) {
            tellSource = false;
            return "{\"turns\":{\"listening\":" + (source != null) + "}}";
        }
        Iterator<Pending> oldest = pending.values().iterator();
        Pending next = oldest.next();
        oldest.remove();
        long age = next.ageMs + (System.nanoTime() - next.atNs) / 1000000;
        return "{\"turns\":{" + next.start + ",\"age_ms\":" + age + "}}";
    }
}
