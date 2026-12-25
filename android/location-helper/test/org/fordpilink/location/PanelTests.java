package org.fordpilink.location;

import static org.fordpilink.location.Tests.check;
import static org.fordpilink.location.Tests.equal;

import java.util.Arrays;
import java.util.Collections;
import java.util.List;
import java.util.Map;
import org.fordpilink.location.ControlTests.Fake;

/** Tests of Waze's turn panel and of the shapes of icons. Every arrow is drawn here. */
final class PanelTests {
    private static final Object LINK = new Object();

    private PanelTests() {}

    /** A screen of Waze and the feed its panel is told to. */
    private static final class Rig {
        final TurnFeed feed = new TurnFeed();
        Fake root;
        int looks;
        int screens;
        Object found;
        final PanelWatch watch = new PanelWatch(new PanelWatch.Screen() {
            @Override
            public Element root() {
                looks++;
                return root;
            }
        }, feed);

        Rig(Fake root) throws Exception {
            this.root = root;
            feed.begin(LINK);
            feed.follow(true, Arrays.asList("navBarDistance", "navBarStreetLine"), true);
            equal(false, next().get("listening"));
        }

        /** Looks once and returns how the panel was told, null for not at all. */
        Object look(long nowMs) throws Exception {
            watch.step(nowMs);
            Object how = null;
            while (true) {
                Thread.currentThread().interrupt();
                try {
                    Map<?, ?> told = next();
                    screens += told.containsKey("screen") ? 1 : 0;
                    how = told.containsKey("panel") ? told.get("panel") : how;
                    found = told.containsKey("found") ? told.get("found") : found;
                } catch (InterruptedException e) {
                    return how;
                }
            }
        }

        Map<?, ?> next() throws Exception {
            return (Map<?, ?>) Json.parseObject(feed.next(LINK)).get("turns");
        }

        void silent() {
            Thread.currentThread().interrupt();
            try {
                throw new AssertionError("told " + feed.next(LINK));
            } catch (InterruptedException expected) {
                // Nothing waited to be sent.
            }
        }
    }

    private static Fake named(String res, String text) {
        Fake node = new Fake(text);
        node.res = res == null ? null : "com.waze:id/" + res;
        return node;
    }

    private static void show(Fake node, boolean visible) {
        node.visible = visible;
        for (Fake child : node.children) {
            show(child, visible);
        }
    }

    /** The panel, the map with its buttons and the bar of the whole drive. */
    private static Fake driving(Fake panel) {
        Fake bar = new Fake(null, new Fake("ETA 3:52 AM"), new Fake("18 min"), new Fake("3.3 mi"));
        return new Fake(null, new Fake(null, panel), new Fake(null, new Fake("25"), bar));
    }

    private static Fake panel(boolean names) {
        return new Fake(null, new Fake(null),
                new Fake(null, named(names ? "navBarDistance" : null, "0.2 miles"),
                        new Fake("Coventry St"), new Fake("Haymarket")));
    }

    static void testThePanelIsFoundByNameAndThenOnlyItIsRead() throws Exception {
        Fake panel = panel(true);
        Rig rig = new Rig(driving(panel));
        equal(PanelWatch.STILL_MS, rig.watch.step(5000));
        Map<?, ?> told = rig.next();
        equal("com.waze", told.get("app"));
        equal("names", told.get("panel"));
        equal("[[, TextView, , ], [navBarDistance, TextView, 0.2 miles, ],"
                + " [, TextView, Coventry St, ], [, TextView, Haymarket, ]]",
                told.get("nodes").toString());
        rig.silent();
        equal(1, rig.looks);

        // A change right after a look waits for its second; more changes add nothing.
        equal(900L, rig.watch.changed(5100));
        equal(PanelWatch.IDLE, rig.watch.changed(5200));
        panel.children.get(1).children.get(0).text = "500 ft";
        for (Fake other : rig.root.children.get(1).children) {
            other.textRead = false;
        }
        rig.watch.step(6000);
        check(rig.next().get("nodes").toString().contains("500 ft"));
        equal(1, rig.looks);
        for (Fake other : rig.root.children.get(1).children) {
            check(!other.textRead);
        }
        // Nothing changed: it is confirmed.
        equal(PanelWatch.STILL_MS, rig.watch.step(8000));
        equal("names", rig.next().get("panel"));
    }

    static void testWithoutNamesOneDistanceBesideANameIsThePanel() throws Exception {
        Rig rig = new Rig(driving(panel(false)));
        rig.watch.step(1000);
        Map<?, ?> screen = rig.next();
        // What the screen is made of has no readable text.
        String shape = screen.get("screen").toString();
        check(shape.contains("[, TextView, 9.9 xxxxx, ]") && shape.contains("xxxxxxxx xx"));
        check(!shape.contains("Coventry") && !shape.contains("18"));
        equal(7.0, screen.get("with_text"));
        Map<?, ?> told = rig.next();
        equal("search", told.get("panel"));
        check(told.get("nodes").toString().contains("Haymarket"));

        // Two that look like one, or no time of arrival: nothing.
        Fake two = driving(panel(false));
        two.add(new Fake(null, new Fake("0.3 mi"), new Fake("Some Burger")));
        Fake noRoute = new Fake(null, panel(false));
        for (Fake root : new Fake[] {two, noRoute, driving(new Fake("Proceed"))}) {
            rig = new Rig(root);
            rig.watch.step(1000);
            check(rig.next().containsKey("screen"));
            equal("none", rig.next().get("panel"));
            rig.silent();
        }
    }

    static void testTheSearchBecomesRare() throws Exception {
        Rig rig = new Rig(driving(new Fake("Proceed")));
        int searches = 0;
        long now = 0;
        while (now < 300000) {
            long wait = rig.watch.step(now);
            check(wait >= PanelWatch.READ_MS);
            now += wait;
            // The map changes all the time.
            long sooner = rig.watch.changed(now - wait + 10);
            now = sooner < 0 ? now : now - wait + 10 + sooner;
            check(rig.watch.changed(now) <= PanelWatch.FIND_MS);
            boolean more = true;
            while (more) {
                try {
                    Thread.currentThread().interrupt();
                    searches += rig.next().containsKey("screen") ? 1 : 0;
                } catch (InterruptedException e) {
                    more = false;
                }
            }
        }
        check(searches >= 5 && searches <= 9);
    }

    static void testAnotherAppInFrontAndAnEndedRouteAreTwoThings() throws Exception {
        Fake panel = panel(true);
        Fake waze = driving(panel);
        Rig rig = new Rig(waze);
        rig.watch.step(1000);
        rig.next();
        // Another app comes to the front; it is not read.
        show(panel, false);
        Fake other = new Fake("Secret");
        other.app = "com.spotify.music";
        rig.root = other;
        equal(PanelWatch.IDLE, rig.watch.step(3000));
        equal("away", rig.next().get("panel"));
        check(!other.textRead);
        equal(PanelWatch.IDLE, rig.watch.step(9000));
        rig.silent();

        show(panel, true);
        rig.root = waze;
        equal(0L, rig.watch.changed(20000));
        rig.watch.step(20000);
        equal("names", rig.next().get("panel"));

        // The panel goes for a moment only, then for good.
        show(panel, false);
        equal(PanelWatch.READ_MS, rig.watch.step(22000));
        check(rig.next().containsKey("screen"));
        show(panel, true);
        equal("names", rig.look(23000));
        show(panel, false);
        equal(null, rig.look(25000));
        equal("none", rig.look(26000));
        equal(0, rig.screens);
    }

    static void testAPanelThatWentBeforeWazeDidDoesNotCountOn() throws Exception {
        Fake panel = panel(true);
        Fake other = new Fake("Secret");
        other.app = "com.spotify.music";
        for (Fake next : new Fake[] {other, null}) {
            Rig rig = new Rig(driving(panel));
            equal("names", rig.look(1000));
            show(panel, false);
            equal(null, rig.look(3000));
            rig.root = next;
            equal("none", rig.look(4000));
            // Nothing is left that could count on.
            equal(null, rig.look(6000));
            show(panel, true);
            rig.root = driving(panel);
            equal("names", rig.look(8000));
        }
    }

    static void testAPartOfThePanelIsNotKept() throws Exception {
        Fake street = named("navBarStreetLine", "Proceed to highlighted route");
        Fake panel = new Fake(null, street);
        Rig rig = new Rig(driving(panel));
        equal("names", rig.look(1000));
        equal(null, rig.look(2000));
        equal(null, rig.look(3000));
        street.text = "Coventry St";
        panel.add(named("navBarDistance", "0.2 miles"));
        rig.watch.step(5000);
        String nodes = rig.next().get("nodes").toString();
        check(nodes.contains("0.2 miles") && nodes.contains("Coventry St"));
        equal(0, rig.screens);

        // A number and its unit may be two elements, also those of a time.
        Fake unit = new Fake("miles");
        panel = new Fake(null, new Fake(null, named("navBarDistance", "0.2"), unit),
                new Fake("Coventry St"));
        rig = new Rig(driving(panel));
        rig.watch.step(1000);
        check(rig.next().get("nodes").toString().contains("Coventry St"));
        unit.text = "min";
        rig = new Rig(driving(panel));
        rig.watch.step(1000);
        check(!rig.next().get("nodes").toString().contains("Coventry St"));
    }

    static void testAPanelThatIsLostAgainAndAgainIsSearchedRarely() throws Exception {
        Fake panel = panel(false);
        Fake kept = panel.children.get(1);
        kept.gone = true;
        Rig rig = new Rig(driving(panel));
        equal("search", rig.look(0));
        Object first = rig.found;
        for (long now = 1000; now < 60000; now += 1000) {
            rig.look(now);
        }
        // At 0, 10 and 30 s.
        equal(3, rig.screens);
        check(!first.equals(rig.found));
        // After a panel that stayed, the pause begins small again.
        kept.gone = false;
        equal("search", rig.look(70000));
        first = rig.found;
        equal("search", rig.look(200000));
        equal(first, rig.found);
        rig.screens = 0;
        kept.gone = true;
        for (long now = 201000; now < 230000; now += 1000) {
            rig.look(now);
        }
        equal(2, rig.screens);
    }

    static void testAFailedLookEndsTheReadingAndWaits() throws Exception {
        Fake panel = panel(true);
        Fake kept = panel.children.get(1);
        Fake distance = kept.children.get(0);
        Rig rig = new Rig(driving(panel));
        equal("names", rig.look(1000));
        kept.broken = true;
        distance.broken = true;
        equal(PanelWatch.WALK_MS, rig.watch.step(3000));
        equal("none", rig.next().get("panel"));
        equal("IllegalStateException", rig.watch.takeFailure());
        // No change of Waze makes the next look come sooner.
        equal(PanelWatch.IDLE, rig.watch.changed(3500));
        equal(PanelWatch.IDLE, rig.watch.changed(9000));
        // Only the first failure in a row is one to log.
        equal(PanelWatch.WALK_MS, rig.watch.step(13000));
        equal(null, rig.watch.takeFailure());
        rig.silent();
        kept.broken = false;
        distance.broken = false;
        equal("names", rig.look(23000));
        kept.broken = true;
        rig.watch.step(25000);
        equal("IllegalStateException", rig.watch.takeFailure());
    }

    static void testTheScreenIsToldOnlyWhenAskedFor() throws Exception {
        Rig rig = new Rig(driving(panel(false)));
        rig.feed.follow(true, Arrays.asList("navBarDistance"), false);
        equal("search", rig.look(1000));
        equal(0, rig.screens);
    }

    static void testNothingOfWazeIsReadUntilThePanelIsAskedFor() throws Exception {
        Rig rig = new Rig(driving(panel(true)));
        rig.feed.follow(true, Collections.<String>emptyList(), true);
        equal(PanelWatch.IDLE, rig.watch.changed(1000));
        equal(PanelWatch.IDLE, rig.watch.step(1000));
        equal(0, rig.looks);
        // A new daemon is told what the old one knew.
        final int[] woken = new int[1];
        rig.feed.setPanelWake(new Runnable() {
            @Override
            public void run() {
                woken[0]++;
            }
        });
        List<String> names = Arrays.asList("navBarDistance");
        for (int i = 1; i <= 2; i++) {
            rig.feed.follow(true, names, false);
            equal(i, woken[0]);
            rig.watch.step(1000 * i);
            rig.next();
            equal("names", rig.next().get("panel"));
        }
        // The listener for notifications has no say in it.
        rig.watch.step(4000);
        rig.feed.setSource(null);
        rig.next();
        equal("names", rig.next().get("panel"));
        rig.feed.end(LINK);
        equal(3, woken[0]);
        equal(PanelWatch.IDLE, rig.watch.step(6000));
    }

    // ---- shapes ----

    /** An arrow from the bottom that bends to the right. */
    private static int[] arrow(int size, double zoom, double dx, double dy, int ground, int ink) {
        int[] argb = new int[size * size];
        for (int i = 0; i < argb.length; i++) {
            double x = ((i % size + 0.5) / size - 0.5 - dx) / zoom + 0.5;
            double y = ((i / size + 0.5) / size - 0.5 - dy) / zoom + 0.5;
            boolean stem = x > 0.2 && x < 0.34 && y > 0.3 && y < 0.9;
            boolean arm = x > 0.2 && x < 0.65 && y > 0.3 && y < 0.44;
            boolean head = x >= 0.6 && x < 0.85 && Math.abs(y - 0.37) < 0.85 - x;
            argb[i] = stem || arm || head ? ink : ground;
        }
        return argb;
    }

    private static int apart(String a, String b) {
        int sum = 0;
        for (int i = 0; i < a.length(); i++) {
            sum += Math.abs(a.charAt(i) - b.charAt(i));
        }
        return sum;
    }

    static void testSizePlaceAndColourDoNotChangeAShape() {
        int size = IconShape.DRAWN_PX;
        String shape = IconShape.of(arrow(size, 1, 0, 0, 0, 0xffffffff), size);
        check(shape.matches("[0-3]{256}"));
        // Kept in a file on the Pi, so this must not change.
        equal("0000000001100000", shape.substring(0, 16));
        equal("0233100000000000", shape.substring(240));
        int ink = shape.replace("0", "").length();
        String[] same = {
            IconShape.of(arrow(size, 1, 0, 0, 0, 0xff202124), size),
            IconShape.of(arrow(size, 0.7, 0.1, -0.05, 0, 0xffffffff), size),
            IconShape.of(arrow(81, 1, 0.02, 0, 0, 0xffffffff), 81),
            // On a ground, by day and by night.
            IconShape.of(arrow(size, 0.8, 0, 0, 0xff0f9d58, 0xffffffff), size),
            IconShape.of(arrow(size, 0.8, 0, 0, 0xffffffff, 0xff000000), size),
        };
        for (String other : same) {
            check(apart(shape, other) <= ink / 4);
        }
    }

    static void testAnArrowOnADiscIsSeenAndADiscIsNone() {
        int size = IconShape.DRAWN_PX;
        int[] disc = arrow(size, 0.6, 0, 0, 0xff1a73e8, 0xffffffff);
        int[] plain = new int[size * size];
        for (int i = 0; i < disc.length; i++) {
            double x = i % size + 0.5 - size / 2.0;
            double y = i / size + 0.5 - size / 2.0;
            boolean inside = x * x + y * y < size * size / 4.0;
            disc[i] = inside ? disc[i] : 0;
            plain[i] = inside ? 0xff1a73e8 : 0;
        }
        String bare = IconShape.of(arrow(size, 1, 0, 0, 0, 0xffffffff), size);
        check(apart(bare, IconShape.of(disc, size)) <= bare.replace("0", "").length() / 4);
        equal(null, IconShape.of(plain, size));
        equal(null, IconShape.of(new int[size * size], size));
        int[] full = new int[size * size];
        Arrays.fill(full, 0xff123456);
        equal(null, IconShape.of(full, size));
    }

    static void testAnotherToneIsKeptApart() {
        int size = IconShape.DRAWN_PX;
        int[] two = arrow(size, 1, 0, 0, 0, 0xffffffff);
        for (int y = 10; y < 30; y++) {
            for (int x = 20; x < 30; x++) {
                two[y * size + x] = 0xff808080;
            }
        }
        String shape = IconShape.of(two, size);
        check(shape.contains("1") && shape.contains("3"));
    }

    static void testAShapeIsAFieldOfItsOwn() throws Exception {
        TurnReport report = new TurnReport(true, null, null);
        report.shape("large", "0123");
        report.shape("small", null);
        Map<String, Object> json = Json.parseObject("{\"x\":1" + report.json() + "}");
        equal("[[large, 0123]]", json.get("shapes").toString());
    }

    static void testTheNamesOfThePanelAreChecked() throws Exception {
        TurnFeed feed = new TurnFeed();
        feed.begin(LINK);
        ControlRequests requests = new ControlRequests(null, null, feed,
                new ControlRequests.Journal() {
                    @Override
                    public void done(String op, String result, long tookMs) {}
                });
        String ask = "{\"id\":1,\"op\":\"turns\",\"on\":true,\"panel\":[";
        check(requests.handle(ask + "\"a b\"]}").contains("\"invalid\""));
        check(requests.handle(ask + "4]}").contains("\"invalid\""));
        equal(0L, feed.panelAsked());
        equal("{\"id\":1,\"ok\":{}}", requests.handle(ask + "\"navBar_1\"]}"));
        equal("[navBar_1]", feed.panelNames().toString());
        check(feed.panelAsked() != 0 && !feed.screenAsked());
        requests.handle(ask + "\"navBar_1\"],\"screen\":true}");
        check(feed.screenAsked());
    }
}
