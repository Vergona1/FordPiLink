package org.fordpilink.location;

import java.util.Arrays;

/** One element as the daemon gets it. */
final class Node {
    /** Longer texts are cut; no label or address comes near this. */
    static final int MAX_TEXT = 1000;

    final int id;
    /** Id of the element around it, or -1. */
    final int parent;
    final String text;
    final String desc;
    final String res;
    final String className;
    final boolean clickable;
    final boolean enabled;
    final boolean checked;
    final boolean editable;
    final boolean scrollable;
    final int[] bounds;

    Node(int id, int parent, Element e) {
        this.id = id;
        this.parent = parent;
        // What a password field holds is not even asked for.
        boolean secret = e.password();
        text = secret ? "" : cut(e.text());
        desc = secret ? "" : cut(e.description());
        res = after(e.resourceName(), '/');
        className = after(e.className(), '.');
        clickable = e.clickable();
        enabled = e.enabled();
        checked = e.checked();
        editable = e.editable();
        scrollable = e.scrollable();
        bounds = e.bounds();
    }

    /** Whether it still says the same and is the same kind of element. */
    boolean sameAs(Node other) {
        return text.equals(other.text) && desc.equals(other.desc)
                && res.equals(other.res) && className.equals(other.className);
    }

    private static String cut(CharSequence text) {
        if (text == null) {
            return "";
        }
        if (text.length() <= MAX_TEXT) {
            return text.toString();
        }
        int end = Character.isHighSurrogate(text.charAt(MAX_TEXT - 1)) ? MAX_TEXT - 1 : MAX_TEXT;
        return text.subSequence(0, end).toString();
    }

    private static String after(CharSequence name, char separator) {
        String all = cut(name);
        return all.substring(all.lastIndexOf(separator) + 1);
    }

    /** Appends the JSON form; what is empty or false is left out. */
    void appendTo(StringBuilder out) {
        out.append("{\"id\":").append(id);
        if (parent >= 0) {
            out.append(",\"parent\":").append(parent);
        }
        string(out, "text", text);
        string(out, "desc", desc);
        string(out, "res", res);
        string(out, "class", className);
        flag(out, "clickable", clickable);
        flag(out, "enabled", enabled);
        flag(out, "checked", checked);
        flag(out, "editable", editable);
        flag(out, "scrollable", scrollable);
        out.append(",\"bounds\":").append(Arrays.toString(bounds).replace(" ", "")).append('}');
    }

    private static void string(StringBuilder out, String name, String value) {
        if (!value.isEmpty()) {
            out.append(",\"").append(name).append("\":");
            Json.quote(out, value);
        }
    }

    private static void flag(StringBuilder out, String name, boolean value) {
        if (value) {
            out.append(",\"").append(name).append("\":true");
        }
    }
}
