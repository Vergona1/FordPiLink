package org.fordpilink.location;

import android.accessibilityservice.AccessibilityService;
import android.app.Notification;
import android.content.Intent;
import android.os.Bundle;
import android.os.Handler;
import android.os.HandlerThread;
import android.os.Parcelable;
import android.os.SystemClock;
import android.util.Log;
import android.view.accessibility.AccessibilityEvent;
import java.util.ArrayList;
import java.util.List;

/**
 * Lets the daemon read and operate Waze and Google Maps, and no other app.
 * Android runs it while it is switched on in the accessibility settings. The
 * work is done on the thread of the {@link ControlClient}, and that for the turn
 * panel of Waze ({@link PanelWatch}) on another one.
 */
public final class ScreenService extends AccessibilityService {
    private final Settle settle = new Settle();
    private final Guidance guidance = new Guidance();
    /** Has a thread of its own: Waze may be slow to answer. */
    private volatile Handler panelHandler;
    private final PanelWatch panel = new PanelWatch(new PanelWatch.Screen() {
        @Override
        public Element root() {
            return AndroidElement.of(getRootInActiveWindow());
        }
    }, ControlLink.TURNS);
    private final Runnable readPanel = new Runnable() {
        @Override
        public void run() {
            readPanelAfter(panel.step(SystemClock.elapsedRealtime()));
            String failure = panel.takeFailure();
            if (failure != null) {
                Log.w(FeedService.TAG, "Turn panel: " + failure);
            }
        }
    };

    private void readPanelAfter(long waitMs) {
        Handler handler = panelHandler;
        if (handler != null && waitMs >= 0) {
            handler.removeCallbacks(readPanel);
            handler.postDelayed(readPanel, waitMs);
        }
    }

    private void stopPanel() {
        ControlLink.TURNS.setPanelWake(null);
        Handler handler = panelHandler;
        panelHandler = null;
        if (handler != null) {
            handler.removeCallbacks(readPanel);
            handler.getLooper().quit();
        }
    }

    private void startPanel() {
        stopPanel();
        HandlerThread thread = new HandlerThread("turn-panel");
        thread.start();
        panelHandler = new Handler(thread.getLooper());
        ControlLink.TURNS.setPanelWake(new Runnable() {
            @Override
            public void run() {
                readPanelAfter(0);
            }
        });
    }

    @Override
    protected void onServiceConnected() {
        startPanel();
        ScreenControl.Device device = new ScreenControl.Device() {
            @Override
            public Element root() {
                return AndroidElement.of(getRootInActiveWindow());
            }

            @Override
            public boolean back() {
                return performGlobalAction(GLOBAL_ACTION_BACK);
            }

            @Override
            public void settle() {
                settle.await(Settle.QUIET_MS, Settle.MAX_MS);
            }
        };
        // Numbers of an earlier run of this app must not fit a new look.
        ScreenControl screen = new ScreenControl(device, SystemClock.elapsedRealtime());
        ControlLink.setHandler(this, new ControlRequests(screen,
                new ControlRequests.GuidanceSource() {
                    @Override
                    public List<String> lines(String app) {
                        return guidance.lines(app, SystemClock.elapsedRealtime());
                    }
                },
                ControlLink.TURNS,
                new ControlRequests.Journal() {
                    @Override
                    public void done(String op, String result, long tookMs) {
                        Log.i(FeedService.TAG, "Screen link: " + op + " " + result
                                + " in " + tookMs + " ms");
                    }
                }));
    }

    @Override
    public void onAccessibilityEvent(AccessibilityEvent event) {
        CharSequence name = event.getPackageName();
        String app = name == null ? "" : name.toString();
        if (!ScreenControl.isAllowed(app)) {
            return;
        }
        if (event.getEventType() == AccessibilityEvent.TYPE_NOTIFICATION_STATE_CHANGED) {
            // The same event type tells about toasts, which carry no notification.
            Parcelable data = event.getParcelableData();
            if (data instanceof Notification) {
                readNotification(app, (Notification) data, event.getText());
            }
        } else {
            settle.changed();
            if (ScreenControl.WAZE.equals(app)) {
                readPanelAfter(panel.changed(SystemClock.elapsedRealtime()));
            }
        }
    }

    private void readNotification(String app, Notification from, List<CharSequence> ticker) {
        if ((from.flags & Notification.FLAG_ONGOING_EVENT) == 0) {
            return;
        }
        List<CharSequence> texts = new ArrayList<CharSequence>();
        Bundle extras = from.extras;
        if (extras != null) {
            texts.add(extras.getCharSequence(Notification.EXTRA_TITLE));
            texts.add(extras.getCharSequence(Notification.EXTRA_TEXT));
            texts.add(extras.getCharSequence(Notification.EXTRA_BIG_TEXT));
            texts.add(extras.getCharSequence(Notification.EXTRA_SUB_TEXT));
            texts.add(extras.getCharSequence(Notification.EXTRA_INFO_TEXT));
        }
        texts.addAll(ticker);
        guidance.put(app, texts, SystemClock.elapsedRealtime());
    }

    @Override
    public void onInterrupt() {
        // It gives no spoken feedback that could be interrupted.
    }

    @Override
    public boolean onUnbind(Intent intent) {
        stopPanel();
        ControlLink.setHandler(this, null);
        return super.onUnbind(intent);
    }
}
