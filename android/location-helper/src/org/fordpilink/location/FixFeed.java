package org.fordpilink.location;

/**
 * Decides what is published and when, so that an old position is never reported
 * as a live one.
 *
 * <p>All {@code nowMs} and {@code receivedMs} arguments are from one monotonic
 * clock that keeps counting while the container is frozen. The wall clock is
 * never consulted: the Pi may have booted with a wrong one.
 *
 * <p>A report is current when its GNSS time keeps up with the monotonic clock.
 * The offset between the two is learned from the reports. One that lags the best
 * offset seen by more than {@link #MAX_LAG_MS} was buffered or replayed and is
 * dropped. When every report lags for {@link #REBASE_AFTER_MS} while its time
 * still advances, the learned offset was the wrong one and is taken anew. A
 * silence of more than {@link #MAX_AGE_MS} starts that wait again: it may have
 * been a freeze, and then lagging reports are a backlog, not a corrected clock.
 *
 * <p>The age of a position follows from its GNSS time, not from its arrival, so
 * a receiver that keeps repeating one instant goes stale too.
 *
 * <p>Not thread safe; {@link FeedService} uses it on the main thread only.
 */
final class FixFeed {
    static final long MAX_LAG_MS = 3000;
    static final long REBASE_AFTER_MS = 10000;
    /** A position older than this is no longer repeated. */
    static final long MAX_AGE_MS = 5000;
    /** Time between repeats. */
    static final long REPEAT_MS = 1000;
    /** Before the first repeat, so that 1 Hz reports with jitter cause none. */
    static final long FIRST_REPEAT_MS = 1500;
    /** While the current receiver gave a fix this recently, others are ignored. */
    static final long SOURCE_HOLD_MS = 3000;

    private static final long NEVER = Long.MIN_VALUE;

    private Fix fix;
    /** The bearing of the last move, or NaN. */
    private double bearingDeg = Double.NaN;
    /** When the car was at {@link #fix}, on the monotonic clock. */
    private long fixAtMs;
    private boolean unpublished;
    private boolean repeating;
    private long publishedAtMs;

    /** The receiver in use, or null. */
    private String source;
    private long sourceFixMs;

    /** GNSS time minus monotonic time of the most punctual report. */
    private long offsetMs = NEVER;
    private long lastTimeMs = NEVER;
    private long laggingSinceMs = NEVER;
    private long laggingLastMs;
    private long laggingFirstTimeMs;

    /** Takes one report. */
    void offer(Report report, long receivedMs) {
        boolean sameSource = report.device.equals(source);
        if (report.fix == null) {
            if (sameSource) {
                // The receiver itself says it has no position: stop at once.
                fix = null;
                source = null;
            }
            return;
        }
        if (!sameSource && source != null && receivedMs - sourceFixMs <= SOURCE_HOLD_MS) {
            return;
        }
        if (report.timeMs == IsoTime.INVALID || !isCurrent(report.timeMs, receivedMs)) {
            return;
        }
        source = report.device;
        sourceFixMs = receivedMs;
        lastTimeMs = report.timeMs;
        fix = report.fix;
        // A receiver tells no course while the car stands, and the car still points
        // the same way. Without a bearing a map may turn to north.
        if (Double.isNaN(fix.bearingDeg)) {
            fix = fix.pointing(bearingDeg);
        } else {
            bearingDeg = fix.bearingDeg;
        }
        fixAtMs = report.timeMs - offsetMs;
        unpublished = true;
    }

    private boolean isCurrent(long timeMs, long receivedMs) {
        long offset = timeMs - receivedMs;
        if (offsetMs == NEVER) {
            offsetMs = offset;
            return true;
        }
        if (offsetMs - offset <= MAX_LAG_MS) {
            laggingSinceMs = NEVER;
            offsetMs = Math.max(offsetMs, offset);
            // Equal times are fine: gpsd may send several reports for one
            // instant, each more complete than the one before.
            return timeMs >= lastTimeMs;
        }
        boolean silence = laggingSinceMs != NEVER && receivedMs - laggingLastMs > MAX_AGE_MS;
        laggingLastMs = receivedMs;
        if (laggingSinceMs == NEVER || silence) {
            laggingSinceMs = receivedMs;
            laggingFirstTimeMs = timeMs;
            return false;
        }
        if (receivedMs - laggingSinceMs < REBASE_AFTER_MS || timeMs <= laggingFirstTimeMs) {
            return false;
        }
        offsetMs = offset;
        laggingSinceMs = NEVER;
        return true;
    }

    /** Whether there is a position recent enough to publish. */
    boolean isLive(long nowMs) {
        return fix != null && nowMs - fixAtMs <= MAX_AGE_MS;
    }

    /**
     * The position to publish now, or null when nothing is due. A returned
     * position counts as published.
     */
    Fix poll(long nowMs) {
        if (!isLive(nowMs) || nextPollDelayMs(nowMs) > 0) {
            return null;
        }
        repeating = !unpublished;
        unpublished = false;
        publishedAtMs = nowMs;
        return fix.aged(nowMs - fixAtMs);
    }

    /** Milliseconds until {@link #poll} should be called again, or -1 for never. */
    long nextPollDelayMs(long nowMs) {
        if (!isLive(nowMs)) {
            return -1;
        }
        if (unpublished) {
            return 0;
        }
        long next = publishedAtMs + (repeating ? REPEAT_MS : FIRST_REPEAT_MS);
        return Math.max(0, next - nowMs);
    }
}
