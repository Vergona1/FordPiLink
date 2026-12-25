package org.fordpilink.location;

import android.app.Notification;
import android.app.NotificationManager;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.SharedPreferences;
import android.location.LocationManager;
import android.os.Handler;
import android.os.IBinder;
import android.os.Looper;
import android.os.SystemClock;
import android.util.Log;

/**
 * Foreground service that feeds gpsd's position to Android's "gps" and "fused"
 * providers. The optional start extras {@code host} (string) and {@code port}
 * (int) say where gpsd is, and are remembered. {@code control_token} (string)
 * and {@code control_port} (int) are for the {@link ControlLink};
 * {@code control_off} (true) ends that.
 */
public final class FeedService extends Service {
    static final String TAG = "FordPiLinkLocation";

    private static final int NOTIFICATION_ID = 1;
    private static final String KEY_HOST = "host";
    private static final String KEY_PORT = "port";
    private static final String KEY_CONTROL_TOKEN = "control_token";
    private static final String KEY_CONTROL_PORT = "control_port";
    private static final String KEY_CONTROL_OFF = "control_off";

    private final Handler handler = new Handler(Looper.getMainLooper());
    private final FixFeed feed = new FixFeed();
    private final Runnable publishTask = new Runnable() {
        @Override
        public void run() {
            publish();
        }
    };

    private TestProvider gps;
    private TestProvider fused;

    private GpsdClient client;
    private String host;
    private int port;

    /** Shown while there is no current position. */
    private String connectionText = "Starting";
    /** Shown while there is one. */
    private String publishText = "";
    private String shownText = connectionText;

    @Override
    public void onCreate() {
        super.onCreate();
        startForeground(NOTIFICATION_ID, notification());
        LocationManager manager =
                (LocationManager) getSystemService(Context.LOCATION_SERVICE);
        gps = new TestProvider(manager, LocationManager.GPS_PROVIDER);
        // LocationManager.FUSED_PROVIDER is newer than the platform we build with.
        fused = new TestProvider(manager, "fused");
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        SharedPreferences saved = getSharedPreferences("gpsd", MODE_PRIVATE);
        String newHost = saved.getString(KEY_HOST, GpsdClient.DEFAULT_HOST);
        int newPort = saved.getInt(KEY_PORT, GpsdClient.DEFAULT_PORT);
        // The intent is null when Android restarts the service after killing it.
        if (intent != null) {
            // Only what was asked for is saved, so that an update of the app can
            // change the defaults.
            SharedPreferences.Editor edit = saved.edit();
            String wantedHost = intent.getStringExtra(KEY_HOST);
            if (wantedHost != null && !wantedHost.trim().isEmpty()) {
                newHost = wantedHost.trim();
                edit.putString(KEY_HOST, newHost);
            }
            if (intent.hasExtra(KEY_PORT)) {
                int wantedPort = intent.getIntExtra(KEY_PORT, 0);
                if (wantedPort >= 1 && wantedPort <= 65535) {
                    newPort = wantedPort;
                    edit.putInt(KEY_PORT, newPort);
                } else {
                    Log.w(TAG, "Ignoring the port extra: not a number from 1 to 65535");
                }
            }
            edit.apply();
        }
        if (client == null || !newHost.equals(host) || newPort != port) {
            host = newHost;
            port = newPort;
            connect();
        }
        // Last, so that the position never waits for it.
        if (intent != null && intent.getBooleanExtra(KEY_CONTROL_OFF, false)) {
            ControlLink.clearTarget(this);
        } else if (intent != null && intent.hasExtra(KEY_CONTROL_TOKEN)) {
            startControl(intent);
        }
        return START_STICKY;
    }

    private void startControl(Intent intent) {
        ControlTarget target = ControlTarget.of(host,
                intent.getIntExtra(KEY_CONTROL_PORT, ControlClient.DEFAULT_PORT),
                intent.getStringExtra(KEY_CONTROL_TOKEN));
        if (target == null) {
            Log.w(TAG, "Ignoring the control extras: not a private address, port and token");
            return;
        }
        ControlLink.setTarget(this, target);
    }

    private void connect() {
        if (client != null) {
            client.close();
        }
        connectionText = "Connecting to gpsd at " + host + ":" + port;
        updateNotification();
        ClientEvents events = new ClientEvents();
        client = new GpsdClient(host, port, GpsdClient.SILENCE_MS, events);
        events.owner = client;
        new Thread(client, "gpsd").start();
    }

    /** Moves the client's events to the main thread. */
    private final class ClientEvents implements GpsdClient.Listener {
        /** Set before the client's thread starts; tells old clients apart. */
        GpsdClient owner;

        @Override
        public void onConnected() {
            showConnection("Connected to gpsd, no current position");
        }

        @Override
        public void onDisconnected(String reason, long retryInMs) {
            Log.i(TAG, "gpsd: " + reason + "; next attempt in " + retryInMs + " ms");
            showConnection("No connection to gpsd at " + host + ":" + port);
        }

        private void showConnection(final String text) {
            handler.post(new Runnable() {
                @Override
                public void run() {
                    if (client == owner) {
                        connectionText = text;
                        updateNotification();
                    }
                }
            });
        }

        @Override
        public void onReport(final Report report) {
            // Taken here: the main thread may run the task much later.
            final long receivedMs = SystemClock.elapsedRealtime();
            handler.post(new Runnable() {
                @Override
                public void run() {
                    if (client == owner) {
                        feed.offer(report, receivedMs);
                        publish();
                    }
                }
            });
        }
    }

    /** Publishes what is due and plans the next repeat. */
    private void publish() {
        handler.removeCallbacks(publishTask);
        long now = SystemClock.elapsedRealtime();
        Fix fix = feed.poll(now);
        if (fix != null) {
            boolean gpsTook = gps.publish(fix);
            boolean fusedTook = fused.publish(fix);
            publishText = gpsTook || fusedTook
                    ? "Sending the car's position"
                    : "Android refused the position: allow android:mock_location";
        }
        updateNotification();
        long delay = feed.nextPollDelayMs(now);
        if (delay >= 0) {
            handler.postDelayed(publishTask, delay);
        }
    }

    private void updateNotification() {
        boolean live = feed.isLive(SystemClock.elapsedRealtime());
        String text = live ? publishText : connectionText;
        if (!text.equals(shownText)) {
            shownText = text;
            Log.i(TAG, text);
            NotificationManager manager =
                    (NotificationManager) getSystemService(Context.NOTIFICATION_SERVICE);
            manager.notify(NOTIFICATION_ID, notification());
        }
    }

    private Notification notification() {
        return Modern.notification(this)
                .setSmallIcon(android.R.drawable.ic_menu_mylocation)
                .setContentTitle("FordPiLink location")
                .setContentText(shownText)
                .setPriority(Notification.PRIORITY_MIN)
                .setOngoing(true)
                .build();
    }

    @Override
    public void onDestroy() {
        if (client != null) {
            client.close();
            client = null;
        }
        handler.removeCallbacksAndMessages(null);
        gps.remove();
        fused.remove();
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }
}
