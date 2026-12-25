package org.fordpilink.location;

/** Waits until an app has stopped changing its screen. */
final class Settle {
    static final int QUIET_MS = 200;
    /** Something that keeps moving never gets quiet. */
    static final int MAX_MS = 1000;

    private long changedAt;

    /** The app changed something. Called on any thread. */
    synchronized void changed() {
        changedAt = System.nanoTime();
    }

    /** Returns after {@code quietMs} without a change, or after {@code maxMs}. */
    synchronized void await(int quietMs, int maxMs) {
        long start = System.nanoTime();
        changedAt = start;
        while (true) {
            long now = System.nanoTime();
            long left = Math.min(changedAt + quietMs * 1000000L - now,
                    start + maxMs * 1000000L - now);
            if (left <= 0) {
                return;
            }
            try {
                wait(left / 1000000 + 1);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
                return;
            }
        }
    }
}
