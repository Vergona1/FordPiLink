package org.fordpilink.location;

import java.io.IOException;
import java.io.OutputStream;
import java.net.InetSocketAddress;
import java.net.Socket;

/**
 * Keeps a connection to the daemon and answers its requests one after the
 * other; news go out beside them. Has no Android dependency, like {@link GpsdClient}.
 */
final class ControlClient implements Runnable {
    interface Handler {
        /** The answer to one line, or null for none. */
        String handle(String line);
    }

    /** Lines the app sends without a request. */
    interface News {
        /** A new connection: what was left of the old one is void. */
        void begin(Object connection);

        /** It ended. Does nothing when a newer one has begun. */
        void end(Object connection);

        /**
         * The next line, waiting for one; null when this connection is over.
         * Called on a thread of its own.
         */
        String next(Object connection) throws InterruptedException;
    }

    /** Receives events on the client's thread. */
    interface Listener {
        void onConnected();

        /** Told once, not again for every failed attempt that follows. */
        void onDisconnected(String reason);
    }

    static final int DEFAULT_PORT = 2948;
    /** Longest line of the protocol. */
    static final int MAX_LINE = 512 * 1024;
    private static final int CONNECT_TIMEOUT_MS = 5000;
    private static final long FIRST_BACKOFF_MS = 1000;
    /** A daemon without this port costs one refused connection in this time. */
    private static final long MAX_BACKOFF_MS = 30000;
    /** A daemon that refuses the token hangs up sooner than this. */
    private static final long ACCEPTED_AFTER_MS = 10000;

    private final String host;
    private final int port;
    private final String token;
    private final Handler handler;
    private final News news;
    private final Listener listener;

    private final Object lock = new Object();
    private boolean closed;
    private boolean awake;
    private Socket socket;
    /** The connection that has the news. */
    private Session telling;

    ControlClient(String host, int port, String token, Handler handler, News news,
            Listener listener) {
        this.host = host;
        this.port = port;
        this.token = token;
        this.handler = handler;
        this.news = news;
        this.listener = listener;
    }

    /** Wait after this many failures in a row: 1, 2, 4, 8, 16, then 30 s. */
    static long backoffMs(int failures) {
        int doublings = Math.min(Math.max(failures - 1, 0), 10);
        return Math.min(FIRST_BACKOFF_MS << doublings, MAX_BACKOFF_MS);
    }

    /** Ends a wait between two attempts. */
    void retryNow() {
        synchronized (lock) {
            awake = true;
            lock.notifyAll();
        }
    }

    /** Makes {@link #run} return soon. The news end at once. */
    void close() {
        synchronized (lock) {
            closed = true;
            closeSocket();
            endNews();
            lock.notifyAll();
        }
    }

    private boolean isClosed() {
        synchronized (lock) {
            return closed;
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

    /** Call with the lock held. */
    private void endNews() {
        if (telling != null) {
            news.end(telling);
            telling = null;
        }
    }

    @Override
    public void run() {
        int failures = 0;
        boolean told = false;
        while (true) {
            Session session = new Session();
            String reason;
            try {
                session.run();
                reason = "the daemon closed the connection";
            } catch (IOException e) {
                reason = e.getClass().getSimpleName();
            }
            failures = session.accepted() ? 1 : failures + 1;
            synchronized (lock) {
                closeSocket();
                if (closed) {
                    return;
                }
            }
            if (session.connected || !told) {
                told = true;
                listener.onDisconnected(reason);
            }
            if (!sleep(backoffMs(failures))) {
                return;
            }
        }
    }

    /** Waits; false when the client was closed meanwhile. */
    private boolean sleep(long ms) {
        long end = System.nanoTime() + ms * 1000000;
        synchronized (lock) {
            while (!closed && !awake) {
                long left = (end - System.nanoTime() + 999999) / 1000000;
                if (left <= 0) {
                    break;
                }
                try {
                    lock.wait(left);
                } catch (InterruptedException e) {
                    return false;
                }
            }
            awake = false;
            return !closed;
        }
    }

    /** One connection. */
    private final class Session {
        boolean connected;
        private boolean served;
        private long connectedAt;

        /** The daemon took the token, so the wait starts small again. */
        boolean accepted() {
            return served || (connected
                    && System.nanoTime() - connectedAt > ACCEPTED_AFTER_MS * 1000000);
        }

        void run() throws IOException {
            Socket s = new Socket();
            synchronized (lock) {
                if (closed) {
                    return;
                }
                socket = s;
            }
            s.connect(new InetSocketAddress(host, port), CONNECT_TIMEOUT_MS);
            // The daemon may ask nothing for hours, so a read never times out.
            s.setKeepAlive(true);
            s.setTcpNoDelay(true);
            OutputStream out = s.getOutputStream();
            send(out, "{\"hello\":1,\"token\":\"" + token + "\"}");
            connected = true;
            connectedAt = System.nanoTime();
            listener.onConnected();
            synchronized (lock) {
                // A newer client may have the news already.
                if (closed) {
                    return;
                }
                telling = this;
                news.begin(this);
            }
            Thread teller = new Thread(new Teller(s, out), "control-news");
            teller.start();
            try {
                LineReader lines = new LineReader(s.getInputStream(), MAX_LINE);
                String line;
                // Nothing is pressed any more for a link that was switched off.
                while ((line = lines.readLine()) != null && !isClosed()) {
                    String answer = handler.handle(line);
                    if (answer != null) {
                        send(out, answer);
                        served = true;
                    }
                }
            } finally {
                // Without a connection nobody asks for the news.
                synchronized (lock) {
                    endNews();
                }
                s.close();
                teller.interrupt();
                try {
                    teller.join();
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                }
            }
        }

        /** Sends the news, also while a request is being worked on. */
        private final class Teller implements Runnable {
            private final Socket socket;
            private final OutputStream out;

            Teller(Socket socket, OutputStream out) {
                this.socket = socket;
                this.out = out;
            }

            @Override
            public void run() {
                try {
                    String line;
                    while ((line = news.next(Session.this)) != null) {
                        send(out, line);
                    }
                } catch (InterruptedException e) {
                    // The connection ended.
                } catch (IOException e) {
                    try {
                        socket.close();
                    } catch (IOException ignored) {
                        // Nothing is left to release.
                    }
                }
            }
        }

        /** One line at a time, whoever sends it. */
        private synchronized void send(OutputStream out, String line) throws IOException {
            out.write((line + "\n").getBytes("UTF-8"));
            out.flush();
        }
    }
}
