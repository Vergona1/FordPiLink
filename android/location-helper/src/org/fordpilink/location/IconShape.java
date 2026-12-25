package org.fordpilink.location;

/**
 * The rough shape of an icon: 16 x 16 cells, each 0 (empty) to 3 (full), cut to
 * the drawing itself. Size, place in the picture and colours do not count, so
 * the same arrow gives nearly the same shape by day and by night. The daemon
 * compares shapes; no picture leaves the app.
 */
final class IconShape {
    static final int CELLS = 16;
    /** Width and height an icon is drawn in for {@link #of}. */
    static final int DRAWN_PX = 96;
    /** Points looked at in each cell, in each direction. */
    private static final int POINTS = 4;
    /** Colours that differ less are one tone; steps of one channel. */
    private static final int ONE_TONE = 60;
    private static final int VISIBLE = 64;

    private IconShape() {}

    /** The 256 cells row by row; null when there is no shape to see. */
    static String of(int[] argb, int width) {
        int[] ink = ink(argb, width);
        int[] box = ink == null ? null : box(ink, width);
        if (box == null) {
            return null;
        }
        int side = Math.max(box[2] - box[0], box[3] - box[1]) + 1;
        if (side < CELLS / 2) {
            return null;
        }
        // The longer side fills the cells, the shorter one is in the middle.
        double x0 = (box[0] + box[2] + 1 - side) / 2.0;
        double y0 = (box[1] + box[3] + 1 - side) / 2.0;
        double step = (double) side / (CELLS * POINTS);
        StringBuilder out = new StringBuilder();
        boolean plain = true;
        for (int cell = 0; cell < CELLS * CELLS; cell++) {
            int sum = 0;
            for (int point = 0; point < POINTS * POINTS; point++) {
                int column = cell % CELLS * POINTS + point % POINTS;
                int row = cell / CELLS * POINTS + point / POINTS;
                int x = (int) Math.floor(x0 + (column + 0.5) * step);
                int y = (int) Math.floor(y0 + (row + 0.5) * step);
                if (x >= box[0] && x <= box[2] && y >= box[1] && y <= box[3]) {
                    sum += ink[y * width + x];
                }
            }
            int level = Math.round(sum * 3f / (POINTS * POINTS * 255));
            plain &= level == 3;
            out.append((char) ('0' + level));
        }
        return plain ? null : out.toString();
    }

    /** Left, top, right and bottom of what is visible; null when nothing is. */
    private static int[] box(int[] ink, int width) {
        int[] box = {width, ink.length, -1, -1};
        for (int i = 0; i < ink.length; i++) {
            if (ink[i] >= VISIBLE) {
                box[0] = Math.min(box[0], i % width);
                box[1] = Math.min(box[1], i / width);
                box[2] = Math.max(box[2], i % width);
                box[3] = i / width;
            }
        }
        return box[2] < 0 ? null : box;
    }

    /** How much each point belongs to the drawing, 0 to 255; null without one. */
    private static int[] ink(int[] argb, int width) {
        int[] ink = new int[argb.length];
        int seen = 0;
        for (int i = 0; i < argb.length; i++) {
            ink[i] = argb[i] >>> 24;
            seen += ink[i] >= VISIBLE ? 1 : 0;
        }
        if (seen * 10L > argb.length * 9L) {
            // No transparent ground: what differs from the colour of the edge.
            return contrast(argb, common(edge(argb, width)));
        }
        int[] box = box(ink, width);
        if (box == null) {
            return null;
        }
        int common = common(argb);
        long area = (long) (box[2] - box[0] + 1) * (box[3] - box[1] + 1);
        if (seen * 100L >= area * 72) {
            // A disc or a sign with the arrow on it, not the arrow alone.
            return contrast(argb, common);
        }
        for (int i = 0; i < argb.length; i++) {
            // The other roads of a junction have a tone of their own.
            if (difference(argb[i], common) > ONE_TONE) {
                ink[i] = ink[i] * 2 / 5;
            }
        }
        return ink;
    }

    private static int[] edge(int[] argb, int width) {
        int height = argb.length / width;
        int[] edge = new int[2 * (width + height)];
        System.arraycopy(argb, 0, edge, 0, width);
        System.arraycopy(argb, argb.length - width, edge, width, width);
        for (int i = 0; i < height; i++) {
            edge[2 * width + i] = argb[i * width];
            edge[2 * width + height + i] = argb[i * width + width - 1];
        }
        return edge;
    }

    private static int[] contrast(int[] argb, int ground) {
        int most = 0;
        int[] ink = new int[argb.length];
        for (int i = 0; i < argb.length; i++) {
            ink[i] = difference(argb[i], ground) * (argb[i] >>> 24) / 255;
            most = Math.max(most, ink[i]);
        }
        if (most < ONE_TONE) {
            return null;
        }
        for (int i = 0; i < ink.length; i++) {
            ink[i] = ink[i] * 255 / most;
        }
        return ink;
    }

    /** The most common colour among the solid points. */
    private static int common(int[] argb) {
        int[] times = new int[512];
        int[] example = new int[512];
        int best = 0;
        for (int pixel : argb) {
            if (pixel >>> 24 >= 192) {
                int rough = (pixel >> 21 & 7) << 6 | (pixel >> 13 & 7) << 3 | (pixel >> 5 & 7);
                if (times[rough]++ == 0) {
                    example[rough] = pixel;
                }
                best = times[rough] > times[best] ? rough : best;
            }
        }
        return example[best];
    }

    private static int difference(int a, int b) {
        int red = Math.abs((a >> 16 & 255) - (b >> 16 & 255));
        int green = Math.abs((a >> 8 & 255) - (b >> 8 & 255));
        return Math.max(red, Math.max(green, Math.abs((a & 255) - (b & 255))));
    }
}
