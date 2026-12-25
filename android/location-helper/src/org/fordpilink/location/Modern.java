package org.fordpilink.location;

import android.app.Notification;
import android.app.NotificationManager;
import android.content.Context;
import android.content.Intent;
import android.location.Location;
import android.os.Build;

/**
 * Calls that are newer than the platform the app is compiled against (API 23).
 * All of them are public API since Android 8 (API 26).
 */
final class Modern {
    private static final int API_26 = 26;
    private static final String CHANNEL = "feed";
    /** NotificationManager.IMPORTANCE_MIN: no sound and no icon in the status bar. */
    private static final int IMPORTANCE_MIN = 1;

    private Modern() {}

    /** A notification builder; Android 8 and later want a channel for it. */
    static Notification.Builder notification(Context context) {
        if (Build.VERSION.SDK_INT >= API_26) {
            try {
                Class<?> type = Class.forName("android.app.NotificationChannel");
                Object channel = type
                        .getConstructor(String.class, CharSequence.class, int.class)
                        .newInstance(CHANNEL, "Position of the car", IMPORTANCE_MIN);
                NotificationManager.class
                        .getMethod("createNotificationChannel", type)
                        .invoke(context.getSystemService(Context.NOTIFICATION_SERVICE), channel);
                return Notification.Builder.class
                        .getConstructor(Context.class, String.class)
                        .newInstance(context, CHANNEL);
            } catch (ReflectiveOperationException e) {
                throw new IllegalStateException(e);
            }
        }
        return new Notification.Builder(context);
    }

    /** The channel of a notification; null before Android 8 and when it has none. */
    static String channelId(Notification from) {
        if (Build.VERSION.SDK_INT >= API_26) {
            try {
                return (String) Notification.class.getMethod("getChannelId").invoke(from);
            } catch (ReflectiveOperationException e) {
                return null;
            }
        }
        return null;
    }

    /** Error of the bearing, degrees (68 %). */
    static void setBearingAccuracy(Location location, float degrees) {
        set(location, "setBearingAccuracyDegrees", degrees);
    }

    /** Error of the speed, m/s (68 %). */
    static void setSpeedAccuracy(Location location, float metersPerSecond) {
        set(location, "setSpeedAccuracyMetersPerSecond", metersPerSecond);
    }

    /** Error of the altitude, m (68 %). */
    static void setVerticalAccuracy(Location location, float meters) {
        set(location, "setVerticalAccuracyMeters", meters);
    }

    private static void set(Location location, String method, float value) {
        if (Build.VERSION.SDK_INT < API_26) {
            return;
        }
        try {
            Location.class.getMethod(method, float.class).invoke(location, value);
        } catch (ReflectiveOperationException e) {
            // The position is good without it.
        }
    }

    /** Starts a service that shows a notification, also from the background. */
    static void startForegroundService(Context context, Intent intent) {
        if (Build.VERSION.SDK_INT >= API_26) {
            try {
                Context.class
                        .getMethod("startForegroundService", Intent.class)
                        .invoke(context, intent);
                return;
            } catch (ReflectiveOperationException e) {
                throw new IllegalStateException(e);
            }
        }
        context.startService(intent);
    }
}
