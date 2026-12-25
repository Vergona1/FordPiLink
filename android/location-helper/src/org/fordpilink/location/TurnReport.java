package org.fordpilink.location;

import java.util.ArrayList;
import java.util.List;

/**
 * What one notification shows, as the daemon is told: its texts by field name,
 * the types of what is not text, and icons as a hash and a rough shape. No
 * picture leaves the app.
 */
final class TurnReport {
    static final int MAX_FIELDS = 60;
    static final int MAX_TEXT = 200;
    static final int MAX_NAME = 60;
    /** Width and height an icon is drawn in for {@link #iconHash}. */
    static final int ICON_PX = 32;

    private final boolean ongoing;
    private final String category;
    private final String channel;
    private final List<String[]> texts = new ArrayList<String[]>();
    private final List<String[]> kinds = new ArrayList<String[]>();
    private final List<String[]> icons = new ArrayList<String[]>();
    private final List<String[]> shapes = new ArrayList<String[]>();

    /** The category and the channel may be null. */
    TurnReport(boolean ongoing, String category, String channel) {
        this.ongoing = ongoing;
        this.category = category;
        this.channel = channel;
    }

    /** A field: the text or number itself, but only the type of anything else. */
    void field(String name, Object value) {
        if (value instanceof CharSequence || value instanceof Number || value instanceof Boolean) {
            String text = value.toString().trim();
            if (!text.isEmpty()) {
                add(texts, name, cut(text, MAX_TEXT));
            }
        } else if (value instanceof CharSequence[]) {
            for (CharSequence line : (CharSequence[]) value) {
                field(name, line);
            }
        } else if (value != null) {
            add(kinds, name, cut(value.getClass().getSimpleName(), MAX_NAME));
        }
    }

    /** An icon by its hash; null for one that could not be drawn. */
    void icon(String name, String hash) {
        if (hash == null) {
            add(kinds, name, "icon");
        } else {
            add(icons, name, hash);
        }
    }

    /** The shape of an icon, see {@link IconShape}; null for none. */
    void shape(String name, String cells) {
        if (cells != null) {
            add(shapes, name, cells);
        }
    }

    private static void add(List<String[]> to, String name, String value) {
        if (to.size() < MAX_FIELDS) {
            to.add(new String[] {cut(name, MAX_NAME), value});
        }
    }

    /** Never ends in half a character. */
    private static String cut(String text, int max) {
        if (text.length() <= max) {
            return text;
        }
        return text.substring(0, Character.isHighSurrogate(text.charAt(max - 1)) ? max - 1 : max);
    }

    /** The members of the JSON object, with a comma in front. */
    String json() {
        StringBuilder out = new StringBuilder(",\"ongoing\":").append(ongoing);
        text(out, "category", category);
        text(out, "channel", channel);
        pairs(out, "texts", texts);
        pairs(out, "kinds", kinds);
        pairs(out, "icons", icons);
        pairs(out, "shapes", shapes);
        return out.toString();
    }

    private static void text(StringBuilder out, String name, String value) {
        if (value != null && !value.isEmpty()) {
            out.append(",\"").append(name).append("\":");
            Json.quote(out, cut(value, MAX_TEXT));
        }
    }

    /** Pairs in a list, because a name can come twice and the order counts. */
    private static void pairs(StringBuilder out, String name, List<String[]> pairs) {
        out.append(",\"").append(name).append("\":[");
        for (int i = 0; i < pairs.size(); i++) {
            out.append(i == 0 ? "[" : ",[");
            Json.quote(out, pairs.get(i)[0]);
            out.append(',');
            Json.quote(out, pairs.get(i)[1]);
            out.append(']');
        }
        out.append(']');
    }

    /**
     * The hash of an icon drawn in {@link #ICON_PX} squared, ARGB; null when it
     * is empty. Colours count roughly: a way may be marked by its colour only,
     * and icons that differ must not get one hash. So the same arrow in another
     * colour is another icon.
     */
    static String iconHash(int[] argb) {
        byte[] rough = new byte[argb.length];
        boolean empty = true;
        for (int i = 0; i < argb.length; i++) {
            int alpha = argb[i] >>> 30;
            if (alpha != 0) {
                empty = false;
                rough[i] = (byte) (alpha << 6 | (argb[i] >> 22 & 3) << 4
                        | (argb[i] >> 14 & 3) << 2 | (argb[i] >> 6 & 3));
            }
        }
        return empty ? null : hash(rough);
    }

    /** A short name for a text that is not to be told. */
    static String hash(String text) {
        byte[] bytes = new byte[2 * text.length()];
        for (int i = 0; i < text.length(); i++) {
            bytes[2 * i] = (byte) (text.charAt(i) >> 8);
            bytes[2 * i + 1] = (byte) text.charAt(i);
        }
        return hash(bytes);
    }

    /** FNV-1a, 64 bits, as 16 hex digits. */
    private static String hash(byte[] bytes) {
        long hash = 0xcbf29ce484222325L;
        for (byte b : bytes) {
            hash = (hash ^ (b & 0xff)) * 0x100000001b3L;
        }
        StringBuilder out = new StringBuilder(Long.toHexString(hash));
        while (out.length() < 16) {
            out.insert(0, '0');
        }
        return out.toString();
    }
}
