package org.fordpilink.location;

import java.io.IOException;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.Socket;
import java.net.SocketTimeoutException;

/**
 * Keeps a connection to gpsd and hands over its TPV reports. Has no Android
 * dependency, so it is tested against a fake server on a plain JDK.
 */
final class GpsdClient implements Runnable {
    /** Receives events on the client's thread. */
    interface Listener {
        void onConnected();

        void onReport(Report report);

        /** The connection failed or ended; another attempt follows. */
        void onDisconnected(String reason, long retryInMs);
    }

    /** The host's address on Waydroid's bridge. */
    static final String DEFAULT_HOST = "192.168.240.1";
    static final int DEFAULT_PORT = 2947;
    /** A silent connection is probed after this long and dropped after twice it. */
    static final int SILENCE_MS = 5000;
    private static final int CONNECT_TIMEOUT_MS = 5000;
    private static final long FIRST_BACKOFF_MS = 2000;
    /** Short enough that a late gpsd is picked up soon after the car starts. */
    private static final long MAX_BACKOFF_MS = 15000;

    private final String host;
    private final int port;
    private final int silenceMs;
    private final Listener listener;

    private final Object lock = new Object();
    private boolean closed;
    private Socket socket;

    GpsdClient(String host, int port, int silenceMs, Listener listener) {
        this.host = host;
        this.port = port;
        this.silenceMs = silenceMs;
        this.listener = listener;
    }

    /** Wait after this many failures in a row: 2, 4, 8, then 15 s. */
    static long backoffMs(int failures) {
        int doublings = Math.min(Math.max(failures - 1, 0), 10);
        return Math.min(FIRST_BACKOFF_MS << doublings, MAX_BACKOFF_MS);
    }

    /** Makes {@link #run} return soon. An event under way may still arrive. */
    void close() {
        synchronized (lock) {
            closed = true;
            closeSocket();
            lock.notifyAll();
        }
    }

    /** Call with the lock held. */
    private void closeSocket() {
        if (socket != null) {
            try {
                socket.close();
            } catch (IOException ignored) {
                // Nothing is left to release.
            }
            socket = null;
        }
    }

    @Override
    public void run() {
        int failures = 0;
        while (true) {
            Session session = new Session();
            String reason;
            try {
                session.run();
                reason = "gpsd closed the connection";
            } catch (IOException e) {
                reason = String.valueOf(e.getMessage());
            }
            failures = session.heardGpsd ? 1 : failures + 1;
            synchronized (lock) {
                closeSocket();
                if (closed) {
                    return;
                }
            }
            long wait = backoffMs(failures);
            listener.onDisconnected(reason, wait);
            if (!sleep(wait)) {
                return;
            }
        }
    }

    /** Waits; false when the client was closed meanwhile. */
    private boolean sleep(long ms) {
        long end = System.nanoTime() + ms * 1000000;
        synchronized (lock) {
            while (!closed) {
                long left = (end - System.nanoTime() + 999999) / 1000000;
                if (left <= 0) {
                    return true;
                }
                try {
                    lock.wait(left);
                } catch (InterruptedException e) {
                    return false;
                }
            }
            return false;
        }
    }

    /** One connection. */
    private final class Session {
        /** A valid message arrived, so the peer is gpsd and backoff restarts. */
        boolean heardGpsd;

        void run() throws IOException {
            Socket s = new Socket();
            synchronized (lock) {
                if (closed) {
                    return;
                }
                socket = s;
            }
            s.connect(new InetSocketAddress(host, port), CONNECT_TIMEOUT_MS);
            s.setSoTimeout(silenceMs);
            OutputStream out = s.getOutputStream();
            send(out, "?WATCH={\"enable\":true,\"json\":true}\n");
            listener.onConnected();
            LineReader lines = new LineReader(s.getInputStream());
            boolean probed = false;
            while (true) {
                String line;
                try {
                    line = lines.readLine();
                } catch (SocketTimeoutException e) {
                    // gpsd says nothing while no receiver sends data, so ask it
                    // something before taking the connection for dead.
                    if (probed) {
                        throw new IOException("gpsd stopped answering");
                    }
                    send(out, "?VERSION;\n");
                    probed = true;
                    continue;
                }
                if (line == null) {
                    return;
                }
                probed = false;
                Report report;
                try {
                    report = Report.parse(line);
                } catch (Json.ParseException e) {
                    // One damaged line; the next one stands on its own.
                    continue;
                }
                heardGpsd = true;
                if (report != null) {
                    listener.onReport(report);
                }
            }
        }

        private void send(OutputStream out, String command) throws IOException {
            out.write(command.getBytes("US-ASCII"));
            out.flush();
        }
    }
}
