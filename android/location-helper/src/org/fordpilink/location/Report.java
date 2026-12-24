package org.fordpilink.location;

import java.util.Map;

/** One gpsd TPV (time, position, velocity) report. */
final class Report {
    /** The receiver path, empty when gpsd did not name one. */
    final String device;
    /** GNSS time in Unix ms, or {@link IsoTime#INVALID}. */
    final long timeMs;
    /** The position, or null when the receiver has no fix. */
    final Fix fix;

    Report(String device, long timeMs, Fix fix) {
        this.device = device;
        this.timeMs = timeMs;
        this.fix = fix;
    }

    /**
     * Reads one line from gpsd.
     *
     * @return the report, or null for any message that is not a TPV
     * @throws Json.ParseException when the line is not a JSON object
     */
    static Report parse(String line) throws Json.ParseException {
        Map<String, Object> json = Json.parseObject(line);
        if (!"TPV".equals(json.get("class"))) {
            return null;
        }
        Object device = json.get("device");
        Object time = json.get("time");
        return new Report(
                device instanceof String ? (String) device : "",
                time instanceof String ? IsoTime.parseMillis((String) time) : IsoTime.INVALID,
                fix(json));
    }

    private static Fix fix(Map<String, Object> json) {
        double mode = number(json, "mode");
        double latitude = number(json, "lat");
        double longitude = number(json, "lon");
        // Written so that a missing (NaN) value fails the test.
        if (!(mode >= 2 && Math.abs(latitude) <= 90 && Math.abs(longitude) <= 180)) {
            return null;
        }
        // Android's altitude is above the ellipsoid, so altHAE comes first.
        // "alt" is the name older gpsd releases used.
        double altitude = number(json, "altHAE");
        if (Double.isNaN(altitude)) {
            altitude = number(json, "altMSL");
        }
        if (Double.isNaN(altitude)) {
            altitude = number(json, "alt");
        }
        double speed = number(json, "speed");
        if (speed < 0) {
            speed = Double.NaN;
        }
        double bearing = number(json, "track");
        if (!Double.isNaN(bearing)) {
            bearing = ((bearing % 360) + 360) % 360;
        }
        double accuracy = number(json, "eph");
        if (!(accuracy > 0)) {
            accuracy = Fix.DEFAULT_ACCURACY_M;
        }
        return new Fix(latitude, longitude, altitude, speed, bearing, accuracy);
    }

    /** A finite number, or NaN when it is missing or of another type. */
    private static double number(Map<String, Object> json, String key) {
        Object value = json.get(key);
        if (!(value instanceof Double) || ((Double) value).isInfinite()) {
            return Double.NaN;
        }
        return (Double) value;
    }
}
