package org.fordpilink.location;

/**
 * Reads the screens of the two navigation apps and presses their buttons. It
 * touches no other app: every look and every act checks the package again.
 */
final class ScreenControl {
    static final String WAZE = "com.waze";
    static final String GOOGLE_MAPS = "com.google.android.apps.maps";

    static final int MAX_TYPED = 1000;
    /** Texts inside a pressed element that must be unchanged too. */
    private static final int MAX_COMPARED = 40;

    /** What Android does for this class. */
    interface Device {
        /** The top element of the window in use, or null. */
        Element root();

        boolean back();

        /** Waits until the app has reacted to an act. */
        void settle();
    }

    private final Device device;
    private long lastNumber;
    /** The newest look; acts can only refer to this one. */
    private Look last;

    /** Look numbers start after {@code firstNumber}. */
    ScreenControl(Device device, long firstNumber) {
        this.device = device;
        lastNumber = firstNumber;
    }

    static boolean isAllowed(String app) {
        return WAZE.equals(app) || GOOGLE_MAPS.equals(app);
    }

    synchronized Look look(String app) throws Refusal {
        last = null;
        last = new Look(++lastNumber, app, front(app));
        return last;
    }

    /** The top element of the app's window. */
    private Element front(String app) throws Refusal {
        if (!isAllowed(app)) {
            throw new Refusal(Refusal.INVALID, "not an app this service works with");
        }
        Element root = device.root();
        if (root == null || !app.equals(root.packageName())) {
            throw new Refusal(Refusal.NOT_FOUND, "the app is not in front");
        }
        return root;
    }

    synchronized Look press(String app, long look, long node) throws Refusal {
        Element element = find(app, look, node);
        checkInside((int) node);
        Element target = element;
        for (int depth = 0; !target.clickable(); depth++) {
            target = depth < Look.MAX_DEPTH ? target.parent() : null;
            if (target == null || !app.equals(target.packageName())) {
                throw new Refusal(Refusal.INVALID, "the element takes no press");
            }
        }
        if (target != element && !target.refresh()) {
            throw changed();
        }
        checkEnabled(target);
        return after(app, target.click());
    }

    synchronized Look setText(String app, long look, long node, String text) throws Refusal {
        if (text.length() > MAX_TYPED) {
            throw new Refusal(Refusal.INVALID, "the text is too long");
        }
        for (int i = 0; i < text.length(); i++) {
            if (Character.isISOControl(text.charAt(i))) {
                throw new Refusal(Refusal.INVALID, "the text has control characters");
            }
        }
        Element element = find(app, look, node);
        if (!element.editable() || element.password()) {
            throw new Refusal(Refusal.INVALID, "the element is not a text field");
        }
        checkEnabled(element);
        return after(app, element.setText(text));
    }

    /** At the end of a list the screen simply stays the same. */
    synchronized Look scroll(String app, long look, long node) throws Refusal {
        Element element = find(app, look, node);
        if (!element.scrollable()) {
            throw new Refusal(Refusal.INVALID, "the element does not scroll");
        }
        element.scrollForward();
        return after(app, true);
    }

    synchronized Look back(String app, long look) throws Refusal {
        checkLook(app, look);
        front(app);
        return after(app, device.back());
    }

    private Look after(String app, boolean done) throws Refusal {
        // Whatever happened, the old screen is no base for another act.
        last = null;
        if (!done) {
            throw new Refusal(Refusal.UNAVAILABLE, "the app did not take it");
        }
        device.settle();
        return look(app);
    }

    private void checkLook(String app, long look) throws Refusal {
        if (last == null || last.number != look || !last.app.equals(app)) {
            throw new Refusal(Refusal.NOT_FOUND, "that look is not the newest one");
        }
    }

    /** The live element of a node, if it is still what the look showed. */
    private Element find(String app, long look, long node) throws Refusal {
        checkLook(app, look);
        // A dialog that opened meanwhile is a window of its own.
        if (front(app).windowId() != last.windowId) {
            throw changed();
        }
        if (node < 0 || node >= last.nodes.size()) {
            throw new Refusal(Refusal.INVALID, "no element has that number");
        }
        checkSame((int) node);
        return last.elements.get((int) node);
    }

    private void checkSame(int id) throws Refusal {
        Element element = last.elements.get(id);
        Node seen = last.nodes.get(id);
        if (!element.refresh() || !last.app.equals(element.packageName()) || !element.visible()
                || !seen.sameAs(new Node(id, seen.parent, element))) {
            throw changed();
        }
    }

    /**
     * Compares the texts inside an element. A list reuses its rows for other
     * entries, and a row itself often has no text that would tell.
     */
    private void checkInside(int id) throws Refusal {
        int compared = 0;
        boolean[] inside = new boolean[last.nodes.size()];
        inside[id] = true;
        for (int i = id + 1; i < inside.length && compared < MAX_COMPARED; i++) {
            Node node = last.nodes.get(i);
            inside[i] = node.parent >= 0 && inside[node.parent];
            if (inside[i] && !(node.text.isEmpty() && node.desc.isEmpty())) {
                compared++;
                checkSame(i);
            }
        }
    }

    private static void checkEnabled(Element element) throws Refusal {
        if (!element.enabled()) {
            throw new Refusal(Refusal.UNAVAILABLE, "the element is switched off");
        }
    }

    private static Refusal changed() {
        return new Refusal(Refusal.NOT_FOUND, "the screen has changed");
    }
}
