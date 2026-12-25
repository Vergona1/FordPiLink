package org.fordpilink.location;

import android.app.Notification;
import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.drawable.BitmapDrawable;
import android.graphics.drawable.Drawable;
import android.graphics.drawable.Icon;
import android.os.Bundle;
import android.os.Handler;
import android.os.Looper;
import android.service.notification.NotificationListenerService;
import android.service.notification.StatusBarNotification;
import android.util.Log;
import android.view.View;
import android.view.ViewGroup;
import android.widget.FrameLayout;
import android.widget.ImageView;
import android.widget.RemoteViews;
import android.widget.TextView;
import java.util.ArrayList;
import java.util.List;

/**
 * Reads the notifications of Waze and Google Maps, for the next turn, while the
 * daemon asks for it. Android sends those of every app: {@link TurnFeed} drops
 * the others by their package name, before anything else of them is read.
 */
public final class TurnListener extends NotificationListenerService {
    private final Handler handler = new Handler(Looper.getMainLooper());
    private final TurnFeed feed = ControlLink.TURNS;
    private boolean connected;

    /** Android's record of a notification. */
    private final class Posted implements TurnFeed.Notice {
        private final StatusBarNotification from;

        Posted(StatusBarNotification from) {
            this.from = from;
        }

        @Override
        public String app() {
            return from.getPackageName();
        }

        @Override
        public String key() {
            return from.getKey();
        }

        @Override
        public long ageMs() {
            return System.currentTimeMillis() - from.getPostTime();
        }

        @Override
        public TurnReport read() {
            return report(from.getNotification());
        }
    }

    @Override
    public void onListenerConnected() {
        connected = true;
        feed.setSource(new TurnFeed.Source() {
            @Override
            public void readAll() {
                handler.post(new Runnable() {
                    @Override
                    public void run() {
                        readActive();
                    }
                });
            }
        });
        Log.i(FeedService.TAG, "Turns: notifications can be read");
    }

    /** Called by Android 7 and later; the platform we build with does not have it. */
    public void onListenerDisconnected() {
        if (connected) {
            connected = false;
            feed.setSource(null);
            Log.i(FeedService.TAG, "Turns: notifications cannot be read");
        }
    }

    @Override
    public void onDestroy() {
        onListenerDisconnected();
        handler.removeCallbacksAndMessages(null);
        super.onDestroy();
    }

    private void readActive() {
        StatusBarNotification[] active = null;
        try {
            active = connected ? getActiveNotifications() : null;
        } catch (RuntimeException e) {
            // The right was taken away a moment ago.
            Log.w(FeedService.TAG, "Turns: " + e.getClass().getSimpleName());
        }
        if (active != null) {
            List<Posted> notices = new ArrayList<Posted>();
            for (StatusBarNotification one : active) {
                notices.add(new Posted(one));
            }
            feed.all(notices);
        }
    }

    @Override
    public void onNotificationPosted(StatusBarNotification notification) {
        if (notification != null) {
            feed.posted(new Posted(notification));
        }
    }

    @Override
    public void onNotificationRemoved(StatusBarNotification notification) {
        if (notification != null) {
            feed.removed(notification.getPackageName(), notification.getKey());
        }
    }

    // What follows runs for the two apps only.

    private TurnReport report(Notification from) {
        boolean ongoing = (from.flags & Notification.FLAG_ONGOING_EVENT) != 0;
        TurnReport out = new TurnReport(ongoing, from.category, Modern.channelId(from));
        try {
            fields(out, from.extras);
            out.field("ticker", from.tickerText);
            icon(out, "large", from.getLargeIcon());
            icon(out, "small", from.getSmallIcon());
            // An app may draw its notification itself.
            RemoteViews own = from.bigContentView != null
                    ? from.bigContentView : from.contentView;
            if (own != null) {
                out.field("own_view", own);
                views(out, own.apply(this, new FrameLayout(this)));
            }
        } catch (RuntimeException e) {
            // Its message may quote a text, so only the type is told.
            out.field("failed", e);
        }
        return out;
    }

    private static void fields(TurnReport out, Bundle extras) {
        if (extras == null) {
            return;
        }
        // The first text is the most important one, and a bundle has no order.
        String[] first = {Notification.EXTRA_TITLE, Notification.EXTRA_TITLE_BIG,
            Notification.EXTRA_TEXT, Notification.EXTRA_BIG_TEXT, Notification.EXTRA_TEXT_LINES};
        List<String> names = new ArrayList<String>();
        for (String name : first) {
            if (extras.containsKey(name)) {
                names.add(name);
            }
        }
        for (String name : extras.keySet()) {
            if (name != null && !names.contains(name)) {
                names.add(name);
            }
        }
        for (String name : names) {
            String shown = name.startsWith("android.") ? name.substring(8) : name;
            try {
                out.field(shown, extras.get(name));
            } catch (RuntimeException e) {
                // A type that only the app itself knows.
                out.field(shown, e);
            }
        }
    }

    private static void views(TurnReport out, View view) {
        if (view.getVisibility() != View.VISIBLE) {
            return;
        }
        String name = "view." + name(view);
        if (view instanceof TextView) {
            out.field(name, ((TextView) view).getText());
        } else if (view instanceof ImageView && ((ImageView) view).getDrawable() != null) {
            icon(out, name, ((ImageView) view).getDrawable());
        }
        out.field(name, view.getContentDescription());
        if (view instanceof ViewGroup) {
            ViewGroup group = (ViewGroup) view;
            for (int i = 0; i < group.getChildCount(); i++) {
                views(out, group.getChildAt(i));
            }
        }
    }

    /** The resource name of a view, or its class. */
    private static String name(View view) {
        if (view.getId() != View.NO_ID) {
            try {
                return view.getResources().getResourceEntryName(view.getId());
            } catch (RuntimeException e) {
                // A number without a name.
            }
        }
        return view.getClass().getSimpleName();
    }

    private void icon(TurnReport out, String name, Icon icon) {
        if (icon != null) {
            icon(out, name, icon.loadDrawable(this));
        }
    }

    /** The hash of an icon, null for one that cannot be drawn or is empty, and its shape. */
    private static void icon(TurnReport out, String name, Drawable icon) {
        int[] small = icon == null ? null : pixels(icon, TurnReport.ICON_PX);
        String hash = small == null ? null : TurnReport.iconHash(small);
        out.icon(name, hash);
        int[] large = hash == null ? null : pixels(icon, IconShape.DRAWN_PX);
        out.shape(name, large == null ? null : IconShape.of(large, IconShape.DRAWN_PX));
    }

    /** Null for a picture that cannot be drawn. */
    private static int[] pixels(Drawable icon, int px) {
        try {
            Drawable drawn = icon;
            if (icon instanceof BitmapDrawable) {
                // A picture in graphics memory cannot be drawn without a copy.
                Bitmap picture = ((BitmapDrawable) icon).getBitmap();
                drawn = new BitmapDrawable(null, picture.copy(Bitmap.Config.ARGB_8888, false));
            }
            Bitmap small = Bitmap.createBitmap(px, px, Bitmap.Config.ARGB_8888);
            drawn.setBounds(0, 0, px, px);
            drawn.draw(new Canvas(small));
            int[] argb = new int[px * px];
            small.getPixels(argb, 0, px, 0, 0, px, px);
            return argb;
        } catch (RuntimeException e) {
            return null;
        }
    }
}
