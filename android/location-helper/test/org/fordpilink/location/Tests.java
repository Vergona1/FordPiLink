package org.fordpilink.location;

import java.io.BufferedReader;
import java.io.ByteArrayInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.InputStreamReader;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.SocketTimeoutException;
import java.nio.charset.StandardCharsets;
import java.time.Instant;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Map;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.TimeUnit;

/** Tests for everything that does not need Android. Run by test.sh. */
public final class Tests {
    private Tests() {}

    public static void main(String[] args) throws Exception {
        int failed = 0;
        int run = 0;
        List<Method> tests = new ArrayList<Method>(Arrays.asList(Tests.class.getDeclaredMethods()));
        tests.addAll(Arrays.asList(ControlTests.class.getDeclaredMethods()));
        tests.addAll(Arrays.asList(TurnTests.class.getDeclaredMethods()));
        tests.addAll(Arrays.asList(PanelTests.class.getDeclaredMethods()));
        for (Method test : tests) {
            if (!test.getName().startsWith("test")) {
                continue;
            }
            run++;
            try {
                test.invoke(null);
                System.out.println("ok      " + test.getName());
            } catch (InvocationTargetException e) {
                failed++;
                System.out.println("FAILED  " + test.getName());
                e.getCause().printStackTrace(System.out);
            }
        }
        System.out.println(run + " tests, " + failed + " failed");
        if (failed > 0 || run == 0) {
            System.exit(1);
        }
    }

    // --- JSON -------------------------------------------------------------

    static void testJsonValues() throws Exception {
        Map<String, Object> v = Json.parseObject(
                " {\"a\":[1,-2.5e1,true,false,null],\"b\":{\"c\":\"x\\n\\u00e9\\\"\"},\"d\":{}} ");
        equal(Arrays.<Object>asList(1.0, -25.0, true, false, null), v.get("a"));
        equal("x\n\u00e9\"", ((Map<?, ?>) v.get("b")).get("c"));
        equal(true, ((Map<?, ?>) v.get("d")).isEmpty());
    }

    static void testJsonRejectsDamage() {
        String deep = "{\"a\":" + new String(new char[5000]).replace("\0", "[");
        for (String bad : new String[] {
            "", "[]", "1", "null", "{", "{}x", "{\"a\"}", "{\"a\":}", "{\"a\":1,}", "{a:1}",
            "{\"a\":01}", "{\"a\":1.}", "{\"a\":+1}", "{\"a\":nan}", "{\"a\":tru}",
            "{\"a\":\"\\x\"}", "{\"a\":\"\\u12g4\"}", "{\"a\":\"\\u12", "{\"a\":\"\t\"}",
            "{\"a\":\"open", "{\"class\":\"TPV\",\"lat\":4", deep}) {
            try {
                Json.parseObject(bad);
            } catch (Json.ParseException expected) {
                continue;
            }
            throw new AssertionError("accepted " + bad);
        }
    }

    // --- Timestamps -------------------------------------------------------

    static void testIsoTimeMatchesTheJdk() {
        for (String text : new String[] {
            "1970-01-01T00:00:00Z", "2000-02-29T23:59:59.999Z", "2026-12-23T21:05:09.5Z",
            "2100-03-01T00:00:00.000Z", "2024-12-31T12:34:56.120000Z"}) {
            equal(Instant.parse(text).toEpochMilli(), IsoTime.parseMillis(text));
        }
        equal(Instant.parse("2017-01-01T00:00:00Z").toEpochMilli(),
                IsoTime.parseMillis("2016-12-31T23:59:60Z"));
    }

    static void testIsoTimeRejectsDamage() {
        for (String bad : new String[] {
            "", "2026-12-23", "2026-12-23T21:05:09", "2026-12-23 21:05:09Z",
            "2026-13-01T00:00:00Z", "2026-02-29T00:00:00Z", "2100-02-29T00:00:00Z",
            "2026-01-01T24:00:00Z", "2026-01-01T00:60:00Z", "2026-01-01T00:00:00.Z",
            "2026-01-01T00:00:00.1x3Z", "2026-01-01T00:00:00+Z", "-026-01-01T00:00:00Z"}) {
            equal(IsoTime.INVALID, IsoTime.parseMillis(bad));
        }
    }

    // --- TPV --------------------------------------------------------------

    static void testReportReadsAFullTpv() throws Exception {
        Report r = Report.parse("{\"class\":\"TPV\",\"device\":\"/dev/ttyACM0\",\"mode\":3,"
                + "\"time\":\"2026-12-23T21:05:09.000Z\",\"lat\":44.5,\"lon\":-110.25,"
                + "\"altHAE\":2000.5,\"altMSL\":2012.0,\"speed\":12.5,\"track\":359.5,\"eph\":3.2}");
        equal("/dev/ttyACM0", r.device);
        equal(Instant.parse("2026-12-23T21:05:09Z").toEpochMilli(), r.timeMs);
        equal(44.5, r.fix.latitude);
        equal(-110.25, r.fix.longitude);
        equal(2000.5, r.fix.altitudeM);
        equal(12.5, r.fix.speedMps);
        equal(359.5, r.fix.bearingDeg);
        equal(3.2, r.fix.accuracyM);
    }

    static void testReportDefaultsForMissingValues() throws Exception {
        Fix f = Report.parse("{\"class\":\"TPV\",\"mode\":2,\"lat\":0,\"lon\":0,"
                + "\"altMSL\":7,\"speed\":-1,\"track\":360,\"eph\":0}").fix;
        equal(7.0, f.altitudeM);
        equal(true, Double.isNaN(f.speedMps));
        equal(0.0, f.bearingDeg);
        equal(Fix.DEFAULT_ACCURACY_M, f.accuracyM);
        f = Report.parse("{\"class\":\"TPV\",\"mode\":2,\"lat\":0,\"lon\":0}").fix;
        equal(true, Double.isNaN(f.altitudeM) && Double.isNaN(f.bearingDeg));
    }

    static void testReportWithoutAUsablePositionHasNoFix() throws Exception {
        for (String fields : new String[] {
            "\"mode\":0", "\"mode\":1,\"lat\":1,\"lon\":2", "\"lat\":1,\"lon\":2",
            "\"mode\":3", "\"mode\":3,\"lat\":1", "\"mode\":3,\"lat\":91,\"lon\":2",
            "\"mode\":3,\"lat\":1,\"lon\":180.5", "\"mode\":3,\"lat\":\"1\",\"lon\":2",
            "\"mode\":3,\"lat\":1e999,\"lon\":2"}) {
            Report r = Report.parse("{\"class\":\"TPV\"," + fields + "}");
            equal(null, r.fix);
            equal(IsoTime.INVALID, r.timeMs);
        }
        equal(null, Report.parse("{\"class\":\"SKY\",\"hdop\":1.1}"));
        equal(null, Report.parse("{}"));
    }

    // --- What is published, and when ---------------------------------------

    /** GNSS time at monotonic time 0 in these tests. */
    private static final long GNSS = 1800000000000L;

    private static Report at(String device, long timeMs, double latitude) {
        return new Report(device, GNSS + timeMs,
                new Fix(latitude, 0, Double.NaN, 10, 0, 5));
    }

    private static Report at(long timeMs) {
        return at("car", timeMs, 1);
    }

    static void testEveryReportIsPublishedOnceAndJitterCausesNoRepeat() {
        FixFeed feed = new FixFeed();
        for (long t = 0; t < 10000; t += 1000) {
            long received = t + (t % 2000 == 0 ? 0 : 400);
            feed.offer(at(t), received);
            equal(0L, feed.nextPollDelayMs(received));
            check(feed.poll(received) != null);
            equal(null, feed.poll(received + 1));
            // Nothing is due before the next report can be there.
            check(feed.nextPollDelayMs(received) > 1400);
        }
    }

    static void testTheBearingOfTheLastMoveStays() {
        FixFeed feed = new FixFeed();
        double none = Double.NaN;
        feed.offer(new Report("car", GNSS, new Fix(1, 0, none, 0, none, 5)), 0);
        check(Double.isNaN(feed.poll(0).bearingDeg));
        feed.offer(new Report("car", GNSS + 500, new Fix(1, 0, none, 9, 270, 5)), 500);
        equal(270.0, feed.poll(500).bearingDeg);
        feed.offer(new Report("car", GNSS + 1000, new Fix(1, 0, none, 0, none, 5)), 1000);
        Fix stands = feed.poll(1000);
        equal(270.0, stands.bearingDeg);
        equal(0.0, stands.speedMps);
        // Also after the fix was lost, and north is a bearing like any other.
        feed.offer(new Report("car", GNSS + 1500, null), 1500);
        feed.offer(new Report("car", GNSS + 2000, new Fix(1, 0, none, none, none, 5)), 2000);
        equal(270.0, feed.poll(2000).bearingDeg);
        feed.offer(new Report("car", GNSS + 2500, new Fix(1, 0, none, 9, 0, 5)), 2500);
        equal(0.0, feed.poll(2500).bearingDeg);
    }

    static void testTheErrorOfTheBearingFollowsTheSpeed() {
        equal(2.0, new Fix(1, 0, 0, 20, 90, 5).bearingAccuracyDeg());
        equal(5.0, new Fix(1, 0, 0, 2, 90, 5).bearingAccuracyDeg());
        equal(10.0, new Fix(1, 0, 0, 0, 90, 5).bearingAccuracyDeg());
        equal(10.0, new Fix(1, 0, 0, Double.NaN, 90, 5).bearingAccuracyDeg());
    }

    static void testRepeatsEachSecondThenStopsWhenTheFeedStops() {
        FixFeed feed = new FixFeed();
        feed.offer(at(0), 0);
        StringBuilder published = new StringBuilder();
        double lastAccuracy = 0;
        long now = 0;
        long delay;
        while ((delay = feed.nextPollDelayMs(now)) >= 0) {
            now += delay;
            Fix f = feed.poll(now);
            if (f != null) {
                published.append(now).append(' ');
                check(f.accuracyM > lastAccuracy);
                lastAccuracy = f.accuracyM;
            }
        }
        equal("0 1500 2500 3500 4500 ", published.toString());
        // 5 m, and 10 m/s for 4.5 s.
        equal(50.0, lastAccuracy);
        equal(null, feed.poll(3600000));
        equal(-1L, feed.nextPollDelayMs(3600000));
    }

    static void testLosingTheFixStopsAtOnce() {
        FixFeed feed = new FixFeed();
        feed.offer(at(0), 0);
        check(feed.poll(0) != null);
        feed.offer(new Report("car", GNSS + 1000, null), 1000);
        equal(false, feed.isLive(1000));
        equal(-1L, feed.nextPollDelayMs(1000));
        // Another receiver may take over without waiting.
        feed.offer(at("usb", 1100, 2), 1100);
        equal(2.0, feed.poll(1100).latitude);
    }

    static void testBufferedReportsAreDroppedAfterAFreeze() {
        FixFeed feed = new FixFeed();
        feed.offer(at(0), 0);
        check(feed.poll(0) != null);
        // The container was frozen for 60 s; the socket delivers the backlog.
        for (long t = 1000; t < 57000; t += 1000) {
            feed.offer(at(t), 60000);
            equal(null, feed.poll(60000));
        }
        feed.offer(at(60000), 60010);
        check(feed.poll(60010) != null);
    }

    static void testASecondFreezeDoesNotMakeTheBacklogLookLive() {
        FixFeed feed = new FixFeed();
        feed.offer(at(0), 0);
        check(feed.poll(0) != null);
        // Frozen again before the first current report arrived.
        for (long t = 1000; t < 57000; t += 1000) {
            feed.offer(at(t), 60000);
        }
        for (long t = 57000; t < 117000; t += 1000) {
            feed.offer(at(t), 120000);
            equal(null, feed.poll(120000));
        }
        feed.offer(at(120000), 120010);
        check(feed.poll(120010) != null);
    }

    static void testAReceiverStuckOnOneInstantGoesStale() {
        FixFeed feed = new FixFeed();
        for (long now = 0; now < 120000; now += 1000) {
            feed.offer(at(0), now);
            boolean published = feed.poll(now) != null;
            check(now <= FixFeed.MAX_AGE_MS ? feed.isLive(now) : !published);
        }
    }

    static void testClockCorrectedBackwardsIsAcceptedAfterAWhile() {
        FixFeed feed = new FixFeed();
        feed.offer(at(86400000), 0);
        long acceptedAt = -1;
        for (long now = 6000; acceptedAt < 0 && now < 60000; now += 1000) {
            feed.offer(at(now), now);
            if (feed.poll(now) != null) {
                acceptedAt = now;
            }
        }
        equal(6000 + FixFeed.REBASE_AFTER_MS, acceptedAt);
        feed.offer(at(17000), 17000);
        check(feed.poll(17000) != null);
    }

    static void testReportsOutOfOrderOrWithoutTimeAreDropped() {
        FixFeed feed = new FixFeed();
        feed.offer(new Report("car", IsoTime.INVALID, at(0).fix), 0);
        equal(null, feed.poll(0));
        feed.offer(at("car", 1000, 1), 1000);
        check(feed.poll(1000) != null);
        feed.offer(at("car", 500, 2), 1100);
        equal(null, feed.poll(1100));
        // The same instant again, more complete: it replaces the content.
        feed.offer(at("car", 1000, 3), 1200);
        equal(3.0, feed.poll(1200).latitude);
    }

    static void testOneReceiverIsUsedAtATime() {
        FixFeed feed = new FixFeed();
        feed.offer(at("car", 0, 1), 0);
        check(feed.poll(0) != null);
        feed.offer(at("usb", 500, 2), 500);
        equal(null, feed.poll(500));
        // An idle second receiver must not take the position away.
        feed.offer(new Report("usb", IsoTime.INVALID, null), 600);
        equal(true, feed.isLive(600));
        // The car stops; after the hold time the other one takes over.
        feed.offer(at("usb", 3500, 2), 3500);
        equal(2.0, feed.poll(3500).latitude);
    }

    // --- Connection -------------------------------------------------------

    static void testLineReaderKeepsPartialLinesAcrossTimeouts() throws Exception {
        final String[] parts = {"ab", null, "c\r\nd", null, "e\n"};
        LineReader lines = new LineReader(new InputStream() {
            private int next;

            @Override
            public int read() {
                throw new UnsupportedOperationException();
            }

            @Override
            public int read(byte[] buffer, int offset, int length) throws IOException {
                if (next == parts.length) {
                    return -1;
                }
                String part = parts[next++];
                if (part == null) {
                    throw new SocketTimeoutException();
                }
                byte[] bytes = part.getBytes(StandardCharsets.UTF_8);
                System.arraycopy(bytes, 0, buffer, offset, bytes.length);
                return bytes.length;
            }
        });
        StringBuilder seen = new StringBuilder();
        while (true) {
            try {
                String line = lines.readLine();
                if (line == null) {
                    break;
                }
                seen.append('[').append(line).append(']');
            } catch (SocketTimeoutException e) {
                seen.append('.');
            }
        }
        equal(".[abc].[de]", seen.toString());
    }

    static void testLineReaderSkipsOverlongLines() throws Exception {
        String full = new String(new char[LineReader.MAX_LINE]).replace('\0', 'x');
        LineReader lines = new LineReader(new ByteArrayInputStream(
                (full + "y\n" + full + "\nok\nunfinished").getBytes(StandardCharsets.UTF_8)));
        equal(full, lines.readLine());
        equal("ok", lines.readLine());
        equal(null, lines.readLine());
    }

    static void testBackoffGrowsToALimit() {
        long[] want = {2000, 2000, 4000, 8000, 15000, 15000};
        for (int i = 0; i < want.length; i++) {
            equal(want[i], GpsdClient.backoffMs(i));
        }
        equal(15000L, GpsdClient.backoffMs(Integer.MAX_VALUE));
    }

    /** Runs a client against a server socket and collects its events. */
    private static final class Rig implements GpsdClient.Listener, AutoCloseable {
        final ServerSocket server;
        final BlockingQueue<String> events = new LinkedBlockingQueue<String>();
        final GpsdClient client;
        final Thread thread;

        Rig(int silenceMs) throws IOException {
            server = new ServerSocket(0, 5, InetAddress.getLoopbackAddress());
            server.setSoTimeout(10000);
            client = new GpsdClient(server.getInetAddress().getHostAddress(),
                    server.getLocalPort(), silenceMs, this);
            thread = new Thread(client, "gpsd-test");
            thread.setDaemon(true);
            thread.start();
        }

        @Override
        public void onConnected() {
            events.add("connected");
        }

        @Override
        public void onReport(Report report) {
            events.add("report " + (report.fix == null ? "none" : report.fix.latitude));
        }

        @Override
        public void onDisconnected(String reason, long retryInMs) {
            events.add("disconnected " + reason + " " + retryInMs);
        }

        void expect(String event) throws InterruptedException {
            equal(event, events.poll(10, TimeUnit.SECONDS));
        }

        @Override
        public void close() throws Exception {
            client.close();
            server.close();
            thread.join(5000);
            check(!thread.isAlive());
        }
    }

    private static void send(Socket socket, String text) throws IOException {
        socket.getOutputStream().write(text.getBytes(StandardCharsets.UTF_8));
    }

    private static BufferedReader reader(Socket socket) throws IOException {
        socket.setSoTimeout(10000);
        return new BufferedReader(
                new InputStreamReader(socket.getInputStream(), StandardCharsets.UTF_8));
    }

    static void testClientWatchesReportsAndReconnects() throws Exception {
        try (Rig rig = new Rig(30000)) {
            try (Socket peer = rig.server.accept()) {
                equal("?WATCH={\"enable\":true,\"json\":true}", reader(peer).readLine());
                rig.expect("connected");
                send(peer, "{\"class\":\"VERSION\",\"release\":\"3.25\"}\r\n{broken\n"
                        + "{\"class\":\"TPV\",\"mode\":3,\"lat\":1.5,\"lon\":2}\n"
                        + "{\"class\":\"TPV\",\"mode\":1}\n");
                rig.expect("report 1.5");
                rig.expect("report none");
            }
            rig.expect("disconnected gpsd closed the connection 2000");
            long start = System.nanoTime();
            try (Socket peer = rig.server.accept()) {
                long waited = (System.nanoTime() - start) / 1000000;
                check(waited >= 1500 && waited < 8000);
                equal("?WATCH={\"enable\":true,\"json\":true}", reader(peer).readLine());
                rig.expect("connected");
            }
        }
    }

    static void testClientProbesASilentServerBeforeGivingUp() throws Exception {
        try (Rig rig = new Rig(300); Socket peer = rig.server.accept()) {
            BufferedReader commands = reader(peer);
            commands.readLine();
            rig.expect("connected");
            // An idle gpsd answers the probe and keeps its connection.
            for (int i = 0; i < 3; i++) {
                equal("?VERSION;", commands.readLine());
                send(peer, "{\"class\":\"VERSION\"}\n");
            }
            equal("?VERSION;", commands.readLine());
            rig.expect("disconnected gpsd stopped answering 2000");
        }
    }

    static void testCloseEndsTheClientWhileItReadsOrWaits() throws Exception {
        Rig rig = new Rig(30000);
        try (Socket peer = rig.server.accept()) {
            rig.expect("connected");
            rig.close();
            check(rig.events.isEmpty());
        }
        rig = new Rig(30000);
        rig.server.accept().close();
        rig.expect("connected");
        check(rig.events.poll(10, TimeUnit.SECONDS).startsWith("disconnected"));
        long start = System.nanoTime();
        rig.close();
        check(System.nanoTime() - start < 1500000000L);
    }

    // --- Checks -----------------------------------------------------------

    static void check(boolean ok) {
        if (!ok) {
            throw new AssertionError();
        }
    }

    static void equal(Object want, Object have) {
        if (want == null ? have != null : !want.equals(have)) {
            throw new AssertionError("want " + want + ", have " + have);
        }
    }
}
