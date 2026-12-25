package org.fordpilink.location;

import java.util.ArrayList;
import java.util.List;

/** One look at an app: its visible elements in reading order. */
final class Look {
    static final int MAX_NODES = 1500;
    /** Elements examined at most, the invisible ones included. */
    static final int MAX_VISITS = 6000;
    static final int MAX_DEPTH = 100;
    /** The daemon waits 3 s for an answer, and an act can take 1 s before its look. */
    static final int MAX_MS = 1500;
    /** Bytes of all nodes together; leaves room for the rest of the 512 KiB line. */
    static final int MAX_BYTES = 500 * 1024;

    final long number;
    final String app;
    final int windowId;
    final List<Node> nodes = new ArrayList<Node>();
    /** The live element of each node. */
    final List<Element> elements = new ArrayList<Element>();
    /** The nodes as JSON, separated by commas. */
    final StringBuilder json = new StringBuilder();

    private final long startedAt = System.nanoTime();
    private int bytes;
    private int visits;
    private boolean full;

    Look(long number, String app, Element root) {
        this.number = number;
        this.app = app;
        windowId = root.windowId();
        add(root, -1, 0);
    }

    /**
     * Android already hands out children in reading order, so walking down
     * the tree keeps it, and a parent always comes before its children.
     */
    private void add(Element element, int parent, int depth) {
        full |= System.nanoTime() - startedAt > MAX_MS * 1000000L;
        if (full || depth > MAX_DEPTH || ++visits > MAX_VISITS
                || !app.equals(element.packageName())) {
            return;
        }
        int inside = parent;
        if (element.visible()) {
            Node node = new Node(nodes.size(), parent, element);
            StringBuilder one = new StringBuilder();
            node.appendTo(one);
            int size = Json.utf8Length(one) + 1;
            if (nodes.size() == MAX_NODES || bytes + size > MAX_BYTES) {
                full = true;
                return;
            }
            bytes += size;
            json.append(nodes.isEmpty() ? "" : ",").append(one);
            nodes.add(node);
            elements.add(element);
            inside = node.id;
        }
        if (element.password()) {
            return;
        }
        int children = element.childCount();
        for (int i = 0; i < children && !full && visits < MAX_VISITS; i++) {
            Element child = element.child(i);
            if (child != null) {
                add(child, inside, depth + 1);
            }
        }
    }
}
