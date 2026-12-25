package org.fordpilink.location;

import static org.fordpilink.location.Tests.check;
import static org.fordpilink.location.Tests.equal;

import java.io.BufferedReader;
import java.io.ByteArrayInputStream;
import java.io.InputStreamReader;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Map;
import java.util.concurrent.BlockingQueue;
import java.util.concurrent.LinkedBlockingQueue;
import java.util.concurrent.TimeUnit;

/** Tests of the screen link: reading, pressing, protocol, connection. */
final class ControlTests {
    private ControlTests() {}

    private static final String TOKEN = new String(new char[64]).replace('\0', 'a');

    /** An element whose fields stand for the live app. */
    static final class Fake implements Element {
        String app = ScreenControl.WAZE;
        int window = 7;
        String text;
        String res;
        boolean visible = true;
        boolean password;
        boolean clickable;
        boolean enabled = true;
        boolean editable;
        boolean scrollable;
        boolean gone;
        boolean broken;
        boolean takes = true;
        boolean textRead;
        int clicks;
        Fake parent;
        final List<Fake> children = new ArrayList<Fake>();

        Fake(String text, Fake... children) {
            this.text = text;
            for (Fake child : children) {
                add(child);
            }
        }

        final void add(Fake child) {
            child.parent = this;
            children.add(child);
        }

        @Override
        public String packageName() {
            return app;
        }

        @Override
        public int windowId() {
            return window;
        }

        @Override
        public CharSequence text() {
            textRead = true;
            return text;
        }

        @Override
        public CharSequence description() {
            return null;
        }

        @Override
        public String resourceName() {
            return res;
        }

        @Override
        public CharSequence className() {
            return "android.widget.TextView";
        }

        @Override
        public boolean visible() {
            return visible;
        }

        @Override
        public boolean password() {
            return password;
        }

        @Override
        public boolean clickable() {
            return clickable;
        }

        @Override
        public boolean enabled() {
            return enabled;
        }

        @Override
        public boolean checked() {
            return false;
        }

        @Override
        public boolean editable() {
            return editable;
        }

        @Override
        public boolean scrollable() {
            return scrollable;
        }

        @Override
        public int[] bounds() {
            return new int[] {1, 2, 3, 4};
        }

        @Override
        public int childCount() {
            return children.size();
        }

        @Override
        public Element child(int index) {
            return children.get(index);
        }

        @Override
        public List<Element> findById(String resourceName) {
            List<Element> found = new ArrayList<Element>();
            if (resourceName.equals(res)) {
                found.add(this);
            }
            for (Fake child : children) {
                found.addAll(child.findById(resourceName));
            }
            return found;
        }

        @Override
        public Element parent() {
            return parent;
        }

        @Override
        public boolean refresh() {
            if (broken) {
                throw new IllegalStateException("broken");
            }
            return !gone;
        }

        @Override
        public boolean click() {
            clicks++;
            return takes;
        }

        @Override
        public boolean setText(String value) {
            text = value;
            return takes;
        }

        @Override
        public boolean scrollForward() {
            return takes;
        }
    }

    private static final class FakeDevice implements ScreenControl.Device {
        Fake root;
        int backs;
        int settled;

        FakeDevice(Fake root) {
            this.root = root;
        }

        @Override
        public Element root() {
            return root;
        }

        @Override
        public boolean back() {
            backs++;
            return true;
        }

        @Override
        public void settle() {
            settled++;
        }
    }

    private static ControlRequests requests(FakeDevice device) {
        return new ControlRequests(new ScreenControl(device, 0),
                new ControlRequests.GuidanceSource() {
                    @Override
                    public List<String> lines(String app) {
                        return Arrays.asList("Turn \"right\"", "0.4 mi");
                    }
                },
                new TurnFeed(),
                new ControlRequests.Journal() {
                    @Override
                    public void done(String op, String result, long tookMs) {}
                });
    }

    private static String act(ControlRequests requests, int look, String action) {
        return requests.handle("{\"id\":9,\"app\":\"com.waze\",\"op\":\"act\",\"look\":" + look
                + ",\"action\":" + action + "}");
    }

    private static final String LOOK = "{\"id\":1,\"app\":\"com.waze\",\"op\":\"look\"}";

    private static void refused(String kind, String answer) {
        if (!answer.startsWith("{\"id\":9,\"error\":{\"kind\":\"" + kind + "\",\"message\":\"")) {
            throw new AssertionError("want " + kind + ", have " + answer);
        }
    }

    // --- Looking ------------------------------------------------------------

    static void testLookIsTheProtocolsForm() {
        Fake button = new Fake("Go \"now\"\n\u00e9");
        button.res = "com.waze:id/goButton";
        button.clickable = true;
        button.enabled = false;
        ControlRequests r = requests(new FakeDevice(new Fake(null, button)));
        equal("{\"id\":1,\"ok\":{\"look\":1,\"nodes\":["
                + "{\"id\":0,\"class\":\"TextView\",\"enabled\":true,\"bounds\":[1,2,3,4]},"
                + "{\"id\":1,\"parent\":0,\"text\":\"Go \\\"now\\\"\\u000a\u00e9\",\"res\":\"goButton\","
                + "\"class\":\"TextView\",\"clickable\":true,\"bounds\":[1,2,3,4]}]}}",
                r.handle(LOOK));
    }

    static void testLookSkipsInvisibleForeignAndPasswordContent() {
        Fake shown = new Fake("shown");
        Fake hidden = new Fake("hidden", shown);
        hidden.visible = false;
        Fake foreign = new Fake("foreign", new Fake("inside"));
        foreign.app = "org.example.bank";
        Fake secret = new Fake("secret", new Fake("dots"));
        secret.password = true;
        Look look = new Look(1, ScreenControl.WAZE, new Fake("root", hidden, foreign, secret));
        equal(3, look.nodes.size());
        equal("shown", look.nodes.get(1).text);
        equal(0, look.nodes.get(1).parent);
        equal("", look.nodes.get(2).text);
        equal(false, secret.textRead);
        equal(false, foreign.textRead);
        equal(false, hidden.textRead);
    }

    static void testLookIsBounded() throws Exception {
        Fake many = new Fake("root");
        for (int i = 0; i < 2000; i++) {
            many.add(new Fake("x"));
        }
        equal(Look.MAX_NODES, new Look(1, ScreenControl.WAZE, many).nodes.size());

        Fake big = new Fake("root");
        String wide = new String(new char[5000]).replace('\0', '\u20ac');
        for (int i = 0; i < 400; i++) {
            big.add(new Fake(wide));
        }
        String answer = requests(new FakeDevice(big)).handle(LOOK);
        int bytes = answer.getBytes(StandardCharsets.UTF_8).length;
        check(bytes > 400 * 1024 && bytes < ControlClient.MAX_LINE);
        Json.parseObject(answer);

        Fake deep = new Fake("0");
        Fake at = deep;
        for (int i = 0; i < 5000; i++) {
            Fake next = new Fake("x");
            at.add(next);
            at = next;
        }
        equal(Look.MAX_DEPTH + 1, new Look(1, ScreenControl.WAZE, deep).nodes.size());
    }

    static void testOtherAppsAreNeverRead() {
        Fake bank = new Fake("balance");
        bank.app = "org.example.bank";
        ControlRequests r = requests(new FakeDevice(bank));
        refused("not_found", r.handle(LOOK.replace("\"id\":1", "\"id\":9")));
        refused("invalid", r.handle("{\"id\":9,\"app\":\"org.example.bank\",\"op\":\"look\"}"));
        refused("invalid", r.handle("{\"id\":9,\"app\":\"org.example.bank\",\"op\":\"guidance\"}"));
        refused("not_found", requests(new FakeDevice(null))
                .handle(LOOK.replace("\"id\":1", "\"id\":9")));
        equal(false, bank.textRead);
    }

    // --- Acting -------------------------------------------------------------

    static void testPressTakesTheNearestClickableAround() {
        Fake label = new Fake("Police");
        Fake row = new Fake(null, new Fake(null, label));
        row.clickable = true;
        Fake root = new Fake(null, row);
        root.clickable = true;
        FakeDevice device = new FakeDevice(root);
        ControlRequests r = requests(device);
        r.handle(LOOK);
        String answer = act(r, 1, "{\"do\":\"press\",\"node\":3}");
        check(answer.startsWith("{\"id\":9,\"ok\":{\"look\":2,\"nodes\":["));
        equal(1, row.clicks);
        equal(0, root.clicks);
        equal(1, device.settled);
    }

    static void testNothingIsPressedWhenTheScreenChanged() {
        Fake label = new Fake("Police");
        Fake row = new Fake(null, label);
        row.clickable = true;
        FakeDevice device = new FakeDevice(new Fake(null, row));
        ControlRequests r = requests(device);
        String press = "{\"do\":\"press\",\"node\":1}";
        r.handle(LOOK);
        // The list gave the row to another entry.
        label.text = "Crash";
        refused("not_found", act(r, 1, press));
        label.text = "Police";
        label.visible = false;
        refused("not_found", act(r, 1, press));
        label.visible = true;
        row.gone = true;
        refused("not_found", act(r, 1, press));
        row.gone = false;
        refused("not_found", act(r, 5, press));
        // A dialog on top, then another app.
        Fake before = device.root;
        device.root = new Fake("dialog");
        device.root.window = 8;
        refused("not_found", act(r, 1, press));
        device.root = new Fake("bank");
        device.root.app = "org.example.bank";
        refused("not_found", act(r, 1, press));
        refused("not_found", act(r, 1, "{\"do\":\"back\"}"));
        equal(0, row.clicks);
        equal(0, device.backs);
        device.root = before;
        check(act(r, 1, press).contains("\"ok\""));
        equal(1, row.clicks);
        // The look before an act is used up.
        refused("not_found", act(r, 1, press));
        equal(1, row.clicks);
    }

    static void testRefusedActs() {
        Fake button = new Fake("Go");
        button.clickable = true;
        button.enabled = false;
        Fake secret = new Fake(null);
        secret.password = true;
        secret.editable = true;
        ControlRequests r = requests(new FakeDevice(new Fake(null, button, secret)));
        r.handle(LOOK);
        refused("unavailable", act(r, 1, "{\"do\":\"press\",\"node\":1}"));
        refused("invalid", act(r, 1, "{\"do\":\"press\",\"node\":0}"));
        refused("invalid", act(r, 1, "{\"do\":\"press\",\"node\":3}"));
        refused("invalid", act(r, 1, "{\"do\":\"press\",\"node\":1.5}"));
        refused("invalid", act(r, 1, "{\"do\":\"press\"}"));
        refused("invalid", act(r, 1, "{\"do\":\"scroll\",\"node\":1}"));
        refused("invalid", act(r, 1, "{\"do\":\"set_text\",\"node\":1,\"text\":\"a\"}"));
        refused("invalid", act(r, 1, "{\"do\":\"set_text\",\"node\":2,\"text\":\"a\"}"));
        refused("invalid", act(r, 1, "{\"do\":\"swipe\"}"));
        refused("invalid", act(r, 1, "[]"));
        button.enabled = true;
        button.takes = false;
        refused("unavailable", act(r, 1, "{\"do\":\"press\",\"node\":1}"));
        equal(1, button.clicks);
    }

    static void testTypeScrollAndBack() {
        Fake field = new Fake("");
        field.editable = true;
        Fake list = new Fake(null);
        list.scrollable = true;
        // The end of a list is no error.
        list.takes = false;
        FakeDevice device = new FakeDevice(new Fake(null, field, list));
        ControlRequests r = requests(device);
        r.handle(LOOK);
        refused("invalid", act(r, 1, "{\"do\":\"set_text\",\"node\":1,\"text\":\"a\\nb\"}"));
        String typed = act(r, 1, "{\"do\":\"set_text\",\"node\":1,\"text\":\"caf\u00e9\"}");
        check(typed.contains("\"look\":2") && typed.contains("\"text\":\"caf\u00e9\""));
        check(act(r, 2, "{\"do\":\"scroll\",\"node\":2}").contains("\"look\":3"));
        check(act(r, 3, "{\"do\":\"back\"}").contains("\"look\":4"));
        equal(1, device.backs);
        equal(3, device.settled);
    }

    // --- Protocol -------------------------------------------------------------

    static void testPingGuidanceAndDamagedRequests() {
        ControlRequests r = requests(new FakeDevice(null));
        equal("{\"id\":4,\"ok\":{}}", r.handle("{\"id\":4,\"op\":\"ping\"}"));
        equal("{\"id\":4,\"ok\":{\"lines\":[\"Turn \\\"right\\\"\",\"0.4 mi\"]}}",
                r.handle("{\"id\":4,\"op\":\"guidance\",\"app\":\"com.waze\"}"));
        for (String bad : new String[] {
            "", "x", "{}", "{\"op\":\"ping\"}", "{\"id\":-1,\"op\":\"ping\"}", "{\"id\":\"1\"}"}) {
            equal(null, r.handle(bad));
        }
        refused("invalid", r.handle("{\"id\":9}"));
        refused("invalid", r.handle("{\"id\":9,\"op\":\"dance\"}"));
        refused("invalid", r.handle("{\"id\":9,\"op\":\"look\"}"));
    }

    static void testAFailureDoesNotQuoteTheScreen() {
        ScreenControl.Device broken = new ScreenControl.Device() {
            @Override
            public Element root() {
                throw new IllegalStateException("1 Main Street");
            }

            @Override
            public boolean back() {
                return false;
            }

            @Override
            public void settle() {}
        };
        final List<String> journal = new ArrayList<String>();
        ControlRequests r = new ControlRequests(new ScreenControl(broken, 0), null, null,
                new ControlRequests.Journal() {
                    @Override
                    public void done(String op, String result, long tookMs) {
                        journal.add(op + " " + result);
                    }
                });
        equal("{\"id\":1,\"error\":{\"kind\":\"internal\",\"message\":\"IllegalStateException\"}}",
                r.handle(LOOK));
        equal(Arrays.asList("look internal"), journal);
    }

    static void testJsonWritingIsReadBack() throws Exception {
        String text = "\u0000\u001f\"\\/\t\u007f\u00e9\u20ac\ud83d\ude00";
        StringBuilder out = new StringBuilder("{\"a\":");
        Json.quote(out, text);
        Map<String, Object> back = Json.parseObject(out.append('}').toString());
        equal(text, back.get("a"));
        equal(text.getBytes(StandardCharsets.UTF_8).length, Json.utf8Length(text));
    }

    static void testGuidanceIsForgottenSoon() {
        Guidance g = new Guidance();
        g.put(ScreenControl.WAZE,
                Arrays.<CharSequence>asList("Turn right", null, " ", "0.4 mi\nMain St", "0.4 mi"),
                1000);
        equal(Arrays.asList("Turn right", "0.4 mi", "Main St"),
                g.lines(ScreenControl.WAZE, 1000 + Guidance.MAX_AGE_MS));
        equal(0, g.lines(ScreenControl.GOOGLE_MAPS, 1000).size());
        equal(0, g.lines(ScreenControl.WAZE, 1001 + Guidance.MAX_AGE_MS).size());
    }

    static void testTargetIsValidated() {
        check(ControlTarget.of("192.168.240.1", 2948, TOKEN) != null);
        check(ControlTarget.of("172.31.0.1", 1, TOKEN) != null);
        for (String host : new String[] {
            null, "", "localhost", "8.8.8.8", "172.32.0.1", "192.168.240.256", "192.168.240.01",
            "192.168.240", "192.168.240.1.evil.example", " 10.0.0.1"}) {
            equal(null, ControlTarget.of(host, 2948, TOKEN));
        }
        equal(null, ControlTarget.of("10.0.0.1", 0, TOKEN));
        equal(null, ControlTarget.of("10.0.0.1", 65536, TOKEN));
        for (String token : new String[] {
            null, "", TOKEN + "a", TOKEN.substring(1), TOKEN.substring(1) + "g",
            TOKEN.substring(1) + "\n"}) {
            equal(null, ControlTarget.of("10.0.0.1", 2948, token));
        }
    }

    // --- Waiting --------------------------------------------------------------

    static void testSettleWaitsForQuietButNotForever() throws Exception {
        final Settle settle = new Settle();
        long start = System.nanoTime();
        settle.await(100, 2000);
        long quiet = (System.nanoTime() - start) / 1000000;
        check(quiet >= 100 && quiet < 1500);
        Thread mover = new Thread() {
            @Override
            public void run() {
                try {
                    while (true) {
                        settle.changed();
                        Thread.sleep(10);
                    }
                } catch (InterruptedException e) {
                    // The test is over.
                }
            }
        };
        mover.start();
        start = System.nanoTime();
        settle.await(400, 900);
        long moving = (System.nanoTime() - start) / 1000000;
        mover.interrupt();
        check(moving >= 900 && moving < 5000);
    }

    // --- Connection -----------------------------------------------------------

    static void testLineReaderGrowsToItsLimit() throws Exception {
        String full = new String(new char[100000]).replace('\0', 'x');
        LineReader lines = new LineReader(new ByteArrayInputStream(
                (full + "y\n" + full + "\nok\n").getBytes(StandardCharsets.UTF_8)), 100000);
        equal(full, lines.readLine());
        equal("ok", lines.readLine());
        equal(null, lines.readLine());
    }

    static void testControlBackoffGrowsToALimit() {
        long[] want = {1000, 1000, 2000, 4000, 8000, 16000, 30000, 30000};
        for (int i = 0; i < want.length; i++) {
            equal(want[i], ControlClient.backoffMs(i));
        }
        equal(30000L, ControlClient.backoffMs(Integer.MAX_VALUE));
    }

    private static final class Events implements ControlClient.Listener {
        final BlockingQueue<String> queue = new LinkedBlockingQueue<String>();

        @Override
        public void onConnected() {
            queue.add("connected");
        }

        @Override
        public void onDisconnected(String reason) {
            queue.add("disconnected");
        }

        void expect(String event) throws InterruptedException {
            equal(event, queue.poll(10, TimeUnit.SECONDS));
        }
    }

    static void testControlClientServesReconnectsAndCloses() throws Exception {
        ServerSocket server = new ServerSocket(0, 5, InetAddress.getLoopbackAddress());
        server.setSoTimeout(10000);
        Events events = new Events();
        ControlClient client = new ControlClient(
                server.getInetAddress().getHostAddress(), server.getLocalPort(), TOKEN,
                requests(new FakeDevice(new Fake("caf\u00e9"))), new TurnFeed(), events);
        Thread thread = new Thread(client, "control-test");
        thread.setDaemon(true);
        thread.start();
        for (int round = 0; round < 2; round++) {
            try (Socket peer = server.accept()) {
                peer.setSoTimeout(10000);
                BufferedReader in = new BufferedReader(
                        new InputStreamReader(peer.getInputStream(), StandardCharsets.UTF_8));
                equal("{\"hello\":1,\"token\":\"" + TOKEN + "\"}", in.readLine());
                events.expect("connected");
                peer.getOutputStream().write(("damaged\n{\"id\":1,\"op\":\"ping\"}\n"
                        + LOOK + "\n").getBytes(StandardCharsets.UTF_8));
                equal("{\"id\":1,\"ok\":{}}", in.readLine());
                check(in.readLine().contains("caf\u00e9"));
            }
            events.expect("disconnected");
            client.retryNow();
        }
        // Nobody listens any more: told once at most, and close ends the wait.
        server.close();
        Thread.sleep(300);
        client.close();
        thread.join(5000);
        check(!thread.isAlive());
        equal(true, events.queue.size() <= 2);
    }
}
