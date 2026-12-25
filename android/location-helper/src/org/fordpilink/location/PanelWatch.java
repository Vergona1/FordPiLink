package org.fordpilink.location;

import java.util.ArrayList;
import java.util.List;
import java.util.regex.Pattern;

/**
 * Reads the turn panel of Waze while Waze is in front: its notification has no
 * turn. Looks at most once a second, after Waze changed something, and then only
 * at the panel. It never brings Waze to the front. Has no Android dependency.
 *
 * <p>How the panel is built has not been seen. It is found by the resource names
 * the daemon gives, else by a distance that stands beside a name. That second
 * way looks at more of the screen, so it is taken rarely, and the daemon is told
 * how the panel was found, with another number for each find.
 *
 * <p>{@link #changed} may be called on any thread, {@link #step} on one only.
 */
final class PanelWatch {
    /** The window in use. */
    interface Screen {
        /** The top element, or null. */
        Element root();
    }

    /** No step is needed until something changes. */
    static final long IDLE = -1;
    /** Least time between two looks. */
    static final long READ_MS = 1000;
    /** A panel that does not change is confirmed this often. */
    static final long STILL_MS = 2000;
    /** Time between two searches by name. */
    static final long FIND_MS = 2000;
    /**
     * Least time between two searches through the screen, also when a panel was found
     * and lost; it doubles up to the second.
     */
    static final long WALK_MS = 10000;
    static final long MAX_WALK_MS = 60000;
    /** Elements looked at in a search, and in the panel. */
    static final int MAX_WALK = 400;
    static final int MAX_PANEL = 40;

    private static final int MAX_DEPTH = 60;
    private static final int MAX_CLIMB = 5;
    private static final int MAX_DISTANCES = 6;
    /** Elements told of a searched screen. */
    private static final int MAX_TOLD = 150;

    private static final Pattern DISTANCE = Pattern.compile("(?i)[0-9][0-9.,/ \u00bc-\u00be]*\\s*"
            + "(m|km|ft|feet|yds?|yards?|mi|miles?|met(er|re)s?)\\.?");
    private static final Pattern TIME = Pattern.compile(
            "(?is).*([0-9]:[0-9]{2}|[0-9]\\s*(h|hrs?|hours?|mins?|minutes?)\\b).*");
    /** A number whose unit may be the next element. */
    private static final Pattern NUMBER =
            Pattern.compile("[0-9][0-9.,/ \u00bc-\u00be]*");
    private static final Pattern TIME_UNIT =
            Pattern.compile("(?i)(h|hrs?|hours?|mins?|minutes?)\\.?");

    private final Screen screen;
    private final TurnFeed feed;

    // Shared, under the lock.
    private boolean dirty;
    /** When the next step comes; negative for never. */
    private long dueAt = IDLE;
    private long notBefore;

    // Of the thread that steps.
    private long asked;
    private Element panel;
    private String how;
    /** The number of the find that {@link #panel} is. */
    private long found;
    /** What the daemon knows: "panel", "part", "none", "away" or null. */
    private String told;
    /** The panel was gone at the last look, with Waze still in front. */
    private boolean missed;
    /** The last look found no window. */
    private boolean noWindow;
    private long findAt;
    private long walkAt;
    private long walkGap;
    private boolean failing;
    private String failure;

    PanelWatch(Screen screen, TurnFeed feed) {
        this.screen = screen;
        this.feed = feed;
    }

    /** Waze changed something. The time until {@link #step} is due, or {@link #IDLE}. */
    long changed(long nowMs) {
        boolean wanted = feed.panelAsked() != 0;
        synchronized (this) {
            long at = Math.max(nowMs, notBefore);
            dirty = wanted;
            if (!wanted || (dueAt >= 0 && dueAt <= at)) {
                return IDLE;
            }
            dueAt = at;
            return at - nowMs;
        }
    }

    /** Looks once. The time until the next step, or {@link #IDLE}. */
    long step(long nowMs) {
        synchronized (this) {
            dirty = false;
            dueAt = IDLE;
            notBefore = nowMs + READ_MS;
        }
        // Without the lock: Waze may be slow to answer.
        long wait;
        try {
            wait = look(nowMs);
            failing = false;
        } catch (RuntimeException e) {
            wait = failed(nowMs, e);
        }
        synchronized (this) {
            if (wait >= 0) {
                dueAt = nowMs + wait;
            }
            if (dirty && (dueAt < 0 || dueAt > notBefore)) {
                dueAt = notBefore;
            }
            return dueAt < 0 ? IDLE : dueAt - nowMs;
        }
    }

    /** The type of the first failure in a row, once; else null. */
    String takeFailure() {
        String now = failure;
        failure = null;
        return now;
    }

    /** What the panel shows is not known any more; Waze is left alone for a while. */
    private long failed(long nowMs, RuntimeException e) {
        if (!failing) {
            // Its message may quote the screen.
            failure = e.getClass().getSimpleName();
        }
        failing = true;
        panel = null;
        missed = false;
        findAt = nowMs;
        tell("none");
        synchronized (this) {
            // No change of Waze makes it sooner.
            notBefore = nowMs + WALK_MS;
        }
        return WALK_MS;
    }

    private long look(long nowMs) {
        long wish = feed.panelAsked();
        if (wish != asked) {
            // Another daemon, or none: it knows nothing yet.
            asked = wish;
            panel = null;
            told = null;
            missed = false;
            findAt = nowMs;
            walkAt = nowMs;
            walkGap = WALK_MS;
        }
        if (wish == 0) {
            return IDLE;
        }
        if (panel != null) {
            if (panel.refresh() && tellPanel()) {
                return STILL_MS;
            }
            // The search by name is cheap and may come at once, the other one not.
            panel = null;
            findAt = nowMs;
            if (nowMs - walkAt >= MAX_WALK_MS) {
                walkGap = WALK_MS;
            }
        }
        Element root = screen.root();
        if (root == null || !ScreenControl.WAZE.equals(root.packageName())) {
            // Between two windows there is none for a moment.
            boolean again = root == null && !noWindow;
            noWindow = root == null;
            if (missed) {
                // The panel went before Waze did, so its turn does not count on.
                missed = false;
                tell("none");
            } else if (told == null || "panel".equals(told)) {
                // Else no reading is left that could count on.
                tell("away");
            }
            return again ? READ_MS : IDLE;
        }
        noWindow = false;
        if (nowMs < findAt) {
            return findAt - nowMs;
        }
        findAt = nowMs + FIND_MS;
        Element part = byName(root);
        if (part != null) {
            // The distance or the road is not there yet. It is not kept, so that the
            // whole panel is looked for again.
            missed = false;
            if (!"part".equals(told)) {
                told = "part";
                send(new Part(part, MAX_PANEL, Texts.PLAIN, true));
            }
            return FIND_MS;
        }
        if (panel == null && nowMs >= walkAt) {
            walkAt = nowMs + walkGap;
            walkGap = Math.min(2 * walkGap, MAX_WALK_MS);
            search(root);
        }
        if (panel != null && tellPanel()) {
            missed = false;
            return STILL_MS;
        }
        panel = null;
        if (!missed && "panel".equals(told)) {
            // It may be changing to the next turn.
            missed = true;
            findAt = nowMs;
            return READ_MS;
        }
        missed = false;
        tell("none");
        return Math.max(walkAt - nowMs, FIND_MS);
    }

    private static boolean isVisible(Element element) {
        return ScreenControl.WAZE.equals(element.packageName()) && element.visible();
    }

    private void tell(String state) {
        if (!state.equals(told)) {
            told = state;
            feed.panel("\"panel\":\"" + state + "\"");
        }
    }

    /** False when the panel shows no text any more. */
    private boolean tellPanel() {
        Part part = new Part(panel, MAX_PANEL, Texts.PLAIN, true);
        if (part.texts == 0) {
            return false;
        }
        told = "panel";
        send(part);
        return true;
    }

    private void send(Part part) {
        feed.panel("\"panel\":\"" + how + "\",\"found\":" + found
                + ",\"nodes\":[" + part.json + "]");
    }

    /**
     * Finds the panel. When there is only an element of it, without a distance and a
     * name around it, that one is returned and no panel is found.
     */
    private Element byName(Element root) {
        Element lone = null;
        for (String name : feed.panelNames()) {
            for (Element named : root.findById(ScreenControl.WAZE + ":id/" + name)) {
                if (!isVisible(named)) {
                    continue;
                }
                how = "names";
                panel = around(named, true);
                if (panel != null) {
                    found++;
                    return null;
                }
                lone = lone == null ? named : lone;
            }
        }
        return lone;
    }

    private void search(Element root) {
        boolean tells = feed.screenAsked();
        Part all = new Part(root, MAX_WALK, tells ? Texts.MASKED : Texts.NONE, false);
        if (tells) {
            feed.screen("\"screen\":[" + all.json + "],\"visited\":" + all.visits
                    + ",\"with_text\":" + all.texts);
        }
        // Without a time of arrival there is no route.
        if (!all.hasTime) {
            return;
        }
        String only = null;
        for (Element distance : all.distances) {
            Element around = around(distance, false);
            if (around == null) {
                continue;
            }
            String one = new Part(around, MAX_PANEL, Texts.PLAIN, false).json.toString();
            if (only != null && !only.equals(one)) {
                // Two that look like it: which one is the panel is not known.
                panel = null;
                return;
            }
            only = one;
            panel = around;
            how = "search";
        }
        if (panel != null) {
            found++;
        }
    }

    /**
     * The smallest part around an element with a distance and a name, or null.
     * {@code split}: the distance may be two elements, a number and its unit.
     */
    private static Element around(Element from, boolean split) {
        Element part = from;
        for (int i = 0; i <= MAX_CLIMB; i++) {
            if (part == null || !ScreenControl.WAZE.equals(part.packageName())) {
                return null;
            }
            Part inside = new Part(part, MAX_PANEL + 1, Texts.NONE, false);
            // What tells times is about the whole drive.
            if (inside.visits > MAX_PANEL || inside.hasTime) {
                return null;
            }
            boolean far = !inside.distances.isEmpty() || (split && inside.hasSplit);
            if (far && inside.names > 0) {
                return part;
            }
            part = part.parent();
        }
        return null;
    }

    /** How texts are written down: not at all, unreadable, or as they are. */
    private enum Texts { NONE, MASKED, PLAIN }

    /** The visible elements of a part of the screen. */
    private static final class Part {
        /** Resource name, class, text and description of each, as JSON. */
        final StringBuilder json = new StringBuilder();
        final List<Element> distances = new ArrayList<Element>();
        int visits;
        int texts;
        int names;
        boolean hasTime;
        /** The number of a distance and its unit follow each other. */
        boolean hasSplit;
        private final int most;
        private final Texts write;
        private final boolean fresh;
        private int told;
        /** The text before when it is only a number, else empty. */
        private String number = "";

        /**
         * {@code fresh}: Android may still have an old text, so each is read from
         * Waze again.
         */
        Part(Element top, int most, Texts write, boolean fresh) {
            this.most = most;
            this.write = write;
            this.fresh = fresh;
            add(top, 0);
        }

        private void add(Element element, int depth) {
            if (depth > MAX_DEPTH || visits >= most
                    || !ScreenControl.WAZE.equals(element.packageName())) {
                return;
            }
            visits++;
            if (element.password()) {
                return;
            }
            if (element.visible()) {
                addVisible(element);
            }
            int children = element.childCount();
            for (int i = 0; i < children && visits < most; i++) {
                Element child = element.child(i);
                if (child != null) {
                    add(child, depth + 1);
                }
            }
        }

        private void addVisible(Element element) {
            String text = whole(element.text());
            String desc = whole(element.description());
            if (fresh && !(text.isEmpty() && desc.isEmpty())) {
                if (!element.refresh() || !element.visible()) {
                    return;
                }
                text = whole(element.text());
                desc = whole(element.description());
            }
            texts += text.isEmpty() && desc.isEmpty() ? 0 : 1;
            hasTime |= TIME.matcher(text).matches() || TIME.matcher(desc).matches();
            if (DISTANCE.matcher(text).matches()) {
                if (distances.size() < MAX_DISTANCES) {
                    distances.add(element);
                }
            } else if (!number.isEmpty() && DISTANCE.matcher(number + " " + text).matches()) {
                hasSplit = true;
            } else if (hasLetter(text)) {
                names++;
            }
            hasTime |= !number.isEmpty() && TIME_UNIT.matcher(text).matches();
            if (!text.isEmpty()) {
                number = NUMBER.matcher(text).matches() ? text : "";
            }
            if (write != Texts.NONE && told < MAX_TOLD) {
                told++;
                String[] fields = {last(element.resourceName(), '/'),
                    last(element.className(), '.'), written(text), written(desc)};
                json.append(told == 1 ? "[" : ",[");
                for (int i = 0; i < fields.length; i++) {
                    json.append(i == 0 ? "" : ",");
                    Json.quote(json, fields[i]);
                }
                json.append(']');
            }
        }

        private String written(String text) {
            return write == Texts.MASKED ? mask(text) : text;
        }

        /** Half a text could be misread, so one that is too long is left out. */
        private static String whole(CharSequence text) {
            String all = text == null ? "" : text.toString().trim();
            return all.length() > TurnReport.MAX_TEXT ? "" : all;
        }

        private static String last(CharSequence name, char separator) {
            String all = whole(name);
            return all.substring(all.lastIndexOf(separator) + 1);
        }

        private static boolean hasLetter(String text) {
            for (int i = 0; i < text.length(); i++) {
                if (Character.isLetter(text.charAt(i))) {
                    return true;
                }
            }
            return false;
        }

        private static String mask(String text) {
            StringBuilder out = new StringBuilder();
            for (int i = 0; i < text.length(); i++) {
                char c = text.charAt(i);
                boolean sign = c < 128 && !Character.isLetter(c);
                out.append(Character.isDigit(c) ? '9' : sign ? c : 'x');
            }
            return out.toString();
        }
    }
}
