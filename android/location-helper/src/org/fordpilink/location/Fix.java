package org.fordpilink.location;

/** One position. Values gpsd did not report are NaN; accuracy is always set. */
final class Fix {
    /** Used when gpsd gives no horizontal error estimate, m. */
    static final double DEFAULT_ACCURACY_M = 5.0;

    /** Error of the speed: the car counts its wheels, m/s. */
    static final double SPEED_ACCURACY_MPS = 0.5;
    /** Below this speed the bearing is that of the last move, m/s. */
    private static final double MOVES_MPS = 1.5;

    final double latitude;
    final double longitude;
    /** Above the WGS 84 ellipsoid when gpsd knows it, else above sea level, m. */
    final double altitudeM;
    final double speedMps;
    /** Course over ground, degrees true in [0, 360). */
    final double bearingDeg;
    final double accuracyM;

    Fix(double latitude, double longitude, double altitudeM, double speedMps,
            double bearingDeg, double accuracyM) {
        this.latitude = latitude;
        this.longitude = longitude;
        this.altitudeM = altitudeM;
        this.speedMps = speedMps;
        this.bearingDeg = bearingDeg;
        this.accuracyM = accuracyM;
    }

    /** Error of the bearing: small while the car moves, larger at walking pace. */
    double bearingAccuracyDeg() {
        return speedMps >= 2 * MOVES_MPS ? 2 : speedMps >= MOVES_MPS ? 5 : 10;
    }

    /** The same position with another bearing. */
    Fix pointing(double bearing) {
        return new Fix(latitude, longitude, altitudeM, speedMps, bearing, accuracyM);
    }

    /**
     * The same position {@code ageMs} later: the error estimate grows by the
     * distance the car may have covered since.
     */
    Fix aged(long ageMs) {
        if (ageMs <= 0 || Double.isNaN(speedMps)) {
            return this;
        }
        return new Fix(latitude, longitude, altitudeM, speedMps, bearingDeg,
                accuracyM + speedMps * ageMs / 1000.0);
    }
}
