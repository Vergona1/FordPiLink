package org.fordpilink.location;

import java.util.ArrayList;
import java.util.List;
import java.util.Map;

/** Answers the daemon's requests, one line each. */
final class ControlRequests implements ControlClient.Handler {
    private static final int MAX_PANEL_NAMES = 100;

    /** Guidance lines of an app; the Android side knows the clock. */
    interface GuidanceSource {
        List<String> lines(String app);
    }

    /** Hears what was done, for the log: never what was on the screen. */
    interface Journal {
        void done(String op, String result, long tookMs);
    }

    private final ScreenControl screen;
    private final GuidanceSource guidance;
    private final TurnFeed turns;
    private final Journal journal;

    ControlRequests(ScreenControl screen, GuidanceSource guidance, TurnFeed turns,
            Journal journal) {
        this.screen = screen;
        this.guidance = guidance;
        this.turns = turns;
        this.journal = journal;
    }

    /** The answer without a line end, or null for a line that has no usable id. */
    @Override
    public String handle(String line) {
        Map<String, Object> request;
        long id;
        try {
            request = Json.parseObject(line);
            id = number(request, "id");
        } catch (Json.ParseException e) {
            return null;
        } catch (Refusal e) {
            return null;
        }
        long start = System.nanoTime();
        StringBuilder out = new StringBuilder("{\"id\":").append(id);
        String op = "unknown";
        String result = "ok";
        try {
            String wanted = string(request, "op");
            StringBuilder ok = new StringBuilder();
            if ("ping".equals(wanted)) {
                op = "ping";
            } else if ("look".equals(wanted)) {
                op = "look";
                append(ok, screen.look(app(request)));
            } else if ("act".equals(wanted)) {
                op = "act";
                append(ok, act(request));
            } else if ("guidance".equals(wanted)) {
                op = "guidance";
                append(ok, guidance.lines(app(request)));
            } else if ("turns".equals(wanted)) {
                op = "turns";
                Object on = request.get("on");
                if (!(on instanceof Boolean)) {
                    throw new Refusal(Refusal.INVALID, "on is missing");
                }
                turns.follow((Boolean) on, panelNames(request.get("panel")),
                        Boolean.TRUE.equals(request.get("screen")));
            } else {
                throw new Refusal(Refusal.INVALID, "unknown op");
            }
            out.append(",\"ok\":{").append(ok).append("}}");
        } catch (Refusal e) {
            result = e.kind;
            error(out, e.kind, e.getMessage());
        } catch (RuntimeException e) {
            // Its message might quote the screen, so only the type is told.
            result = Refusal.INTERNAL;
            error(out, Refusal.INTERNAL, e.getClass().getSimpleName());
        }
        journal.done(op, result, (System.nanoTime() - start) / 1000000);
        return out.toString();
    }

    private Look act(Map<String, Object> request) throws Refusal {
        String app = app(request);
        long look = number(request, "look");
        Object value = request.get("action");
        if (!(value instanceof Map)) {
            throw new Refusal(Refusal.INVALID, "action is missing");
        }
        Map<?, ?> action = (Map<?, ?>) value;
        String what = string(action, "do");
        if ("press".equals(what)) {
            return screen.press(app, look, number(action, "node"));
        }
        if ("set_text".equals(what)) {
            return screen.setText(app, look, number(action, "node"), string(action, "text"));
        }
        if ("scroll".equals(what)) {
            return screen.scroll(app, look, number(action, "node"));
        }
        if ("back".equals(what)) {
            return screen.back(app, look);
        }
        throw new Refusal(Refusal.INVALID, "unknown action");
    }

    /** Without them, as an older daemon asks, the panel of Waze is not read. */
    private static List<String> panelNames(Object value) throws Refusal {
        List<String> names = new ArrayList<String>();
        if (value instanceof List) {
            for (Object name : (List<?>) value) {
                if (!(name instanceof String) || !((String) name).matches("\\w{1,80}")
                        || names.size() == MAX_PANEL_NAMES) {
                    throw new Refusal(Refusal.INVALID, "bad names of the panel");
                }
                names.add((String) name);
            }
        }
        return names;
    }

    private static String app(Map<?, ?> from) throws Refusal {
        String app = string(from, "app");
        if (!ScreenControl.isAllowed(app)) {
            throw new Refusal(Refusal.INVALID, "not an app this service works with");
        }
        return app;
    }

    private static String string(Map<?, ?> from, String name) throws Refusal {
        Object value = from.get(name);
        if (!(value instanceof String)) {
            throw new Refusal(Refusal.INVALID, name + " is missing");
        }
        return (String) value;
    }

    /** A whole number that a double holds exactly. */
    private static long number(Map<?, ?> from, String name) throws Refusal {
        Object value = from.get(name);
        if (value instanceof Double) {
            double number = (Double) value;
            if (number >= 0 && number <= 9007199254740991.0 && number == Math.rint(number)) {
                return (long) number;
            }
        }
        throw new Refusal(Refusal.INVALID, name + " is missing");
    }

    private static void append(StringBuilder out, Look look) {
        out.append("\"look\":").append(look.number)
                .append(",\"nodes\":[").append(look.json).append(']');
    }

    private static void append(StringBuilder out, List<String> lines) {
        out.append("\"lines\":[");
        for (int i = 0; i < lines.size(); i++) {
            out.append(i == 0 ? "" : ",");
            Json.quote(out, lines.get(i));
        }
        out.append(']');
    }

    private static void error(StringBuilder out, String kind, String message) {
        out.append(",\"error\":{\"kind\":\"").append(kind).append("\",\"message\":");
        Json.quote(out, message);
        out.append("}}");
    }
}
