package org.fordpilink.location;

import static org.fordpilink.location.Tests.check;
import static org.fordpilink.location.Tests.equal;

import java.io.BufferedReader;
import java.io.InputStreamReader;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.util.Arrays;
import java.util.Collections;
import java.util.List;
import java.util.Map;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.TimeUnit;

/** Tests of the reports about notifications. */
final class TurnTests {
    /** The connection of the tests that have no real one. */
    private static final Object LINK = new Object();
    private static final List<String> NO_PANEL = Collections.emptyList();

    private TurnTests() {}

    private static class Fake implements TurnFeed.Notice {
        final String app;
        final String key;
        final String title;
        long ageMs;

        Fake(String app, String key, String title) {
            this.app = app;
            this.key = key;
            this.title = title;
        }

        @Override
        public String app() {
            return app;
        }

        @Override
        public String key() {
            return key;
        }

        @Override
        public long ageMs() {
            return ageMs;
        }

        @Override
        public TurnReport read() {
            TurnReport report = new TurnReport(true, "navigation", null);
            report.field("title", title);
            return report;
        }
    }

    /** One of another app: anything but its package is not to be touched. */
    private static final class Foreign implements TurnFeed.Notice {
        private final String app;

        Foreign(String app) {
            this.app = app;
        }

        @Override
        public String app() {
            return app;
        }

        @Override
        public String key() {
            throw new AssertionError("read the key of " + app);
        }

        @Override
        public long ageMs() {
            throw new AssertionError("read the time of " + app);
        }

        @Override
        public TurnReport read() {
            throw new AssertionError("read a notification of " + app);
        }
    }

    private static final class CountingSource implements TurnFeed.Source {
        int asked;

        @Override
        public void readAll() {
            asked++;
        }
    }

    private static Fake waze(String key, String title) {
        return new Fake(ScreenControl.WAZE, key, title);
    }

    /** A feed whose daemon has asked, with a listener. */
    private static TurnFeed followed() throws Exception {
        TurnFeed feed = new TurnFeed();
        feed.begin(LINK);
        feed.setSource(new CountingSource());
        feed.follow(true, NO_PANEL, false);
        equal("{\"turns\":{\"listening\":true}}", feed.next(LINK));
        return feed;
    }

    private static Map<?, ?> next(TurnFeed feed) throws Exception {
        return (Map<?, ?>) Json.parseObject(feed.next(LINK)).get("turns");
    }

    private static Object title(Map<?, ?> turns) {
        return ((List<?>) ((List<?>) turns.get("texts")).get(0)).get(1);
    }

    /** Nothing waits to be sent: an interrupted wait is all that comes. */
    private static void silent(TurnFeed feed) {
        Thread.currentThread().interrupt();
        String line;
        try {
            line = feed.next(LINK);
        } catch (InterruptedException expected) {
            return;
        }
        Thread.interrupted();
        throw new AssertionError("told " + line);
    }

    static void testNotificationsOfOtherAppsAreNotLookedAt() throws Exception {
        TurnFeed feed = followed();
        for (String app : new String[] {null, "", "com.example.mail", "com.waze.other", "COM.WAZE"}) {
            Foreign other = new Foreign(app);
            feed.posted(other);
            feed.all(Arrays.asList(other));
            feed.removed(app, "k");
        }
        silent(feed);
        feed.all(Arrays.asList(new Foreign("com.example.mail"), waze("k", "a")));
        equal("com.waze", next(feed).get("app"));
        silent(feed);
    }

    static void testNothingIsReadUntilTheDaemonAsks() throws Exception {
        TurnFeed feed = new TurnFeed();
        CountingSource source = new CountingSource();
        feed.setSource(source);
        TurnFeed.Notice unread = new TurnFeed.Notice() {
            @Override
            public String app() {
                return ScreenControl.WAZE;
            }

            @Override
            public String key() {
                return "k";
            }

            @Override
            public long ageMs() {
                return 0;
            }

            @Override
            public TurnReport read() {
                throw new AssertionError("read without a request");
            }
        };
        // A late request of a connection that has ended.
        feed.follow(true, NO_PANEL, false);
        feed.posted(unread);
        feed.begin(LINK);
        feed.posted(unread);
        equal(0, source.asked);
        silent(feed);
        // What is already there is read then.
        feed.follow(true, NO_PANEL, false);
        equal(1, source.asked);
        equal(true, next(feed).get("listening"));
        // A new connection starts without a wish.
        feed.begin(LINK);
        feed.posted(unread);
        silent(feed);
        // The end of an older one leaves the wish of the newest alone.
        feed.follow(true, NO_PANEL, false);
        feed.end(new Object());
        equal(true, next(feed).get("listening"));
        feed.posted(waze("a", "0.4 mi"));
        // Its own end stops the reading and drops what waits.
        feed.end(LINK);
        equal(null, feed.next(LINK));
        feed.posted(unread);
        feed.setSource(source);
        equal(2, source.asked);
    }

    static void testOnlyTheNewestStateOfEachWaits() throws Exception {
        TurnFeed feed = followed();
        feed.posted(waze("a", "0.4 mi"));
        feed.posted(new Fake(ScreenControl.GOOGLE_MAPS, "b", "200 m"));
        feed.posted(waze("a", "0.3 mi"));
        Map<?, ?> first = next(feed);
        equal("0.3 mi", title(first));
        equal(TurnReport.hash("a"), first.get("key"));
        equal("navigation", first.get("category"));
        equal(null, first.get("gone"));
        equal("com.google.android.apps.maps", next(feed).get("app"));
        // The end replaces what was not sent yet.
        feed.posted(waze("a", "0.2 mi"));
        feed.removed(ScreenControl.WAZE, "a");
        Map<?, ?> end = next(feed);
        equal(true, end.get("gone"));
        equal(TurnReport.hash("a"), end.get("key"));
        // One that nobody was told of has no end.
        feed.removed(ScreenControl.WAZE, "a");
        silent(feed);
    }

    static void testTheActiveOnesReplaceWhatWasKnown() throws Exception {
        TurnFeed feed = followed();
        feed.posted(waze("a", "1"));
        feed.posted(waze("b", "2"));
        next(feed);
        next(feed);
        feed.all(Arrays.asList(waze("b", "3")));
        equal(true, next(feed).get("gone"));
        equal("3", title(next(feed)));
        feed.all(Collections.<Fake>emptyList());
        equal(TurnReport.hash("b"), next(feed).get("key"));
        silent(feed);
    }

    static void testALostListenerIsToldAndItsReturnReadsAgain() throws Exception {
        TurnFeed feed = followed();
        feed.posted(waze("a", "1"));
        feed.setSource(null);
        equal(false, next(feed).get("listening"));
        silent(feed);
        CountingSource back = new CountingSource();
        feed.setSource(back);
        equal(1, back.asked);
        equal(true, next(feed).get("listening"));
        feed.follow(false, NO_PANEL, false);
        feed.setSource(null);
        silent(feed);
    }

    static void testTheAgeGrowsWhileAReportWaits() throws Exception {
        TurnFeed feed = followed();
        Fake old = waze("a", "1");
        old.ageMs = 5000;
        feed.posted(old);
        Thread.sleep(60);
        double age = (Double) next(feed).get("age_ms");
        check(age >= 5050 && age < 15000);
        // After a change of the clock nobody knows: it counts as old.
        old.ageMs = -1;
        feed.posted(old);
        check((Double) next(feed).get("age_ms") >= TurnFeed.UNKNOWN_AGE_MS);
    }

    static void testAReportHoldsTextsAndOnlyTypesOfTheRest() throws Exception {
        TurnReport report = new TurnReport(false, null, "nav \"1\"");
        report.field("title", new StringBuilder(" 0.4 mi\u00a0"));
        report.field("lines", new CharSequence[] {"a", null, "", "b"});
        report.field("progress", 7);
        report.field("showWhen", true);
        report.field("empty", " ");
        report.field("nothing", null);
        report.field("user", new java.util.Date());
        report.icon("large", "00ff");
        report.icon("small", null);
        Map<String, Object> json = Json.parseObject("{\"x\":1" + report.json() + "}");
        equal(false, json.get("ongoing"));
        equal(null, json.get("category"));
        equal("nav \"1\"", json.get("channel"));
        equal("[[title, 0.4 mi\u00a0], [lines, a], [lines, b], [progress, 7], [showWhen, true]]",
                json.get("texts").toString());
        equal("[[user, Date], [small, icon]]", json.get("kinds").toString());
        equal("[[large, 00ff]]", json.get("icons").toString());
    }

    static void testAReportIsBounded() throws Exception {
        TurnReport report = new TurnReport(true, null, null);
        String wide = new String(new char[TurnReport.MAX_TEXT]).replace("\0", "\ud83d\ude00");
        for (int i = 0; i < 3 * TurnReport.MAX_FIELDS; i++) {
            report.field("x" + wide, "x" + wide);
        }
        List<?> texts = (List<?>) Json.parseObject("{\"x\":1" + report.json() + "}").get("texts");
        equal(TurnReport.MAX_FIELDS, texts.size());
        String text = (String) ((List<?>) texts.get(0)).get(1);
        equal(TurnReport.MAX_TEXT - 1, text.length());
        check(!Character.isHighSurrogate(text.charAt(text.length() - 1)));
    }

    static void testAnIconIsAHashOfItsRoughPicture() {
        int[] icon = new int[TurnReport.ICON_PX * TurnReport.ICON_PX];
        equal(null, TurnReport.iconHash(icon));
        icon[5] = 0x3fffffff;
        equal(null, TurnReport.iconHash(icon));
        icon[40] = 0xffff0000;
        String one = TurnReport.iconHash(icon);
        check(one.matches("[0-9a-f]{16}"));
        // Kept in a file on the Pi, so it must never change.
        equal("af64724c8602eb6e", TurnReport.iconHash(new int[] {0xffffffff}));
        icon[40] = 0xfff00505;
        equal(one, TurnReport.iconHash(icon));
        icon[40] = 0xff0000ff;
        check(!one.equals(TurnReport.iconHash(icon)));
        icon[40] = 0;
        icon[41] = 0xffff0000;
        check(!one.equals(TurnReport.iconHash(icon)));
    }

    /** Whether a notification would be read now. */
    private static boolean reads(TurnFeed feed) {
        final boolean[] read = new boolean[1];
        feed.posted(new Fake(ScreenControl.WAZE, "probe", "x") {
            @Override
            public TurnReport read() {
                read[0] = true;
                return super.read();
            }
        });
        return read[0];
    }

    /** Has the daemon's end ask for the turns; the hello comes before the answers. */
    private static void follow(Socket peer) throws Exception {
        peer.setSoTimeout(5000);
        BufferedReader in = new BufferedReader(
                new InputStreamReader(peer.getInputStream(), StandardCharsets.UTF_8));
        peer.getOutputStream().write("follow\n".getBytes(StandardCharsets.UTF_8));
        for (int i = 0; i < 3; i++) {
            check(in.readLine() != null);
        }
    }

    static void testNothingIsReadAfterTheConnection() throws Exception {
        final TurnFeed feed = new TurnFeed();
        feed.setSource(new CountingSource());
        final CountDownLatch looking = new CountDownLatch(1);
        final CountDownLatch release = new CountDownLatch(1);
        final CountDownLatch lost = new CountDownLatch(1);
        ControlClient.Handler handler = new ControlClient.Handler() {
            @Override
            public String handle(String line) {
                if (line.equals("follow")) {
                    feed.follow(true, NO_PANEL, false);
                    return "asked";
                }
                looking.countDown();
                try {
                    release.await(10, TimeUnit.SECONDS);
                } catch (InterruptedException e) {
                    return null;
                }
                return "looked";
            }
        };
        ServerSocket server = new ServerSocket(0, 5, InetAddress.getLoopbackAddress());
        server.setSoTimeout(10000);
        ControlClient client = new ControlClient(server.getInetAddress().getHostAddress(),
                server.getLocalPort(), "t", handler, feed, new ControlClient.Listener() {
                    @Override
                    public void onConnected() {}

                    @Override
                    public void onDisconnected(String reason) {
                        lost.countDown();
                    }
                });
        Thread thread = new Thread(client, "turn-end-test");
        thread.setDaemon(true);
        thread.start();
        // The daemon goes away, and there is no new connection yet.
        try (Socket peer = server.accept()) {
            follow(peer);
            check(reads(feed));
        }
        check(lost.await(5, TimeUnit.SECONDS));
        check(!reads(feed));
        // The link is switched off for good, during a slow look.
        client.retryNow();
        try (Socket peer = server.accept()) {
            follow(peer);
            check(reads(feed));
            peer.getOutputStream().write("look\n".getBytes(StandardCharsets.UTF_8));
            check(looking.await(5, TimeUnit.SECONDS));
            client.close();
            check(!reads(feed));
            // A newer client keeps its wish when the old one is done.
            feed.begin(LINK);
            feed.follow(true, NO_PANEL, false);
            release.countDown();
            thread.join(5000);
            check(!thread.isAlive());
            check(reads(feed));
        }
        server.close();
    }

    static void testAReportOvertakesASlowRequest() throws Exception {
        final TurnFeed feed = new TurnFeed();
        feed.setSource(new CountingSource());
        final CountDownLatch release = new CountDownLatch(1);
        ControlClient.Handler slow = new ControlClient.Handler() {
            @Override
            public String handle(String line) {
                if (line.equals("follow")) {
                    feed.follow(true, NO_PANEL, false);
                    return "asked";
                }
                try {
                    release.await(10, TimeUnit.SECONDS);
                } catch (InterruptedException e) {
                    return null;
                }
                return "looked";
            }
        };
        ServerSocket server = new ServerSocket(0, 5, InetAddress.getLoopbackAddress());
        server.setSoTimeout(10000);
        ControlClient client = new ControlClient(server.getInetAddress().getHostAddress(),
                server.getLocalPort(), "t", slow, feed, new ControlClient.Listener() {
                    @Override
                    public void onConnected() {}

                    @Override
                    public void onDisconnected(String reason) {}
                });
        Thread thread = new Thread(client, "turn-test");
        thread.setDaemon(true);
        thread.start();
        for (int round = 0; round < 2; round++) {
            try (Socket peer = server.accept()) {
                peer.setSoTimeout(5000);
                BufferedReader in = new BufferedReader(
                        new InputStreamReader(peer.getInputStream(), StandardCharsets.UTF_8));
                in.readLine();
                peer.getOutputStream().write("follow\n".getBytes(StandardCharsets.UTF_8));
                // The two threads may send these in either order.
                String both = in.readLine() + in.readLine();
                check(both.contains("asked") && both.contains("\"listening\":true"));
                if (round == 0) {
                    peer.getOutputStream().write("look\n".getBytes(StandardCharsets.UTF_8));
                    feed.posted(waze("a", "0.4 mi"));
                    check(in.readLine().contains("0.4 mi"));
                    release.countDown();
                    equal("looked", in.readLine());
                }
            }
            client.retryNow();
        }
        client.close();
        thread.join(5000);
        check(!thread.isAlive());
        server.close();
    }

    static void testTheDaemonsRequestTurnsReportsOnAndOff() throws Exception {
        TurnFeed feed = new TurnFeed();
        feed.begin(LINK);
        ControlRequests requests = new ControlRequests(null, null, feed,
                new ControlRequests.Journal() {
                    @Override
                    public void done(String op, String result, long tookMs) {}
                });
        equal("{\"id\":1,\"ok\":{}}", requests.handle("{\"id\":1,\"op\":\"turns\",\"on\":true}"));
        equal(false, next(feed).get("listening"));
        requests.handle("{\"id\":2,\"op\":\"turns\",\"on\":false}");
        feed.posted(waze("a", "1"));
        silent(feed);
        check(requests.handle("{\"id\":3,\"op\":\"turns\"}").contains("\"invalid\""));
    }
}
