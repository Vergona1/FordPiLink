package org.fordpilink.location;

import android.content.Context;
import android.content.SharedPreferences;
import android.util.Log;

/**
 * Runs the {@link ControlClient} while the screen service is on and the daemon
 * has given a token. So a connection means that the apps can be read. Used on
 * the main thread only, by both services.
 */
final class ControlLink {
    private static final String PREFS = "control";
    private static final String KEY_HOST = "host";
    private static final String KEY_PORT = "port";
    private static final String KEY_TOKEN = "token";

    /** What the notifications of the two apps show; filled by {@link TurnListener}. */
    static final TurnFeed TURNS = new TurnFeed();

    private static ControlClient.Handler handler;
    private static ControlClient client;
    private static ControlTarget connectedTo;

    private ControlLink() {}

    /** The daemon said where it listens. Kept in the app's private storage. */
    static void setTarget(Context context, ControlTarget target) {
        context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit()
                .putString(KEY_HOST, target.host)
                .putInt(KEY_PORT, target.port)
                .putString(KEY_TOKEN, target.token)
                .apply();
        update(context);
    }

    /** The daemon wants no link any more: ends it and forgets the token. */
    static void clearTarget(Context context) {
        context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit().clear().apply();
        stop();
    }

    /** The screen service came ({@code requests}) or went (null). */
    static void setHandler(Context context, ControlClient.Handler requests) {
        stop();
        handler = requests;
        update(context);
    }

    private static void update(Context context) {
        SharedPreferences saved = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE);
        ControlTarget target = ControlTarget.of(saved.getString(KEY_HOST, null),
                saved.getInt(KEY_PORT, 0), saved.getString(KEY_TOKEN, null));
        if (handler == null || target == null) {
            return;
        }
        if (client != null && target.sameAs(connectedTo)) {
            client.retryNow();
            return;
        }
        stop();
        connectedTo = target;
        client = new ControlClient(target.host, target.port, target.token, handler,
                TURNS, new LogListener());
        new Thread(client, "control").start();
    }

    private static void stop() {
        if (client != null) {
            client.close();
            client = null;
        }
    }

    private static final class LogListener implements ControlClient.Listener {
        @Override
        public void onConnected() {
            Log.i(FeedService.TAG, "Screen link: connected");
        }

        @Override
        public void onDisconnected(String reason) {
            Log.i(FeedService.TAG, "Screen link: no connection (" + reason + "); trying again");
        }
    }
}
