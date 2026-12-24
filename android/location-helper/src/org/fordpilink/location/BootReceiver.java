package org.fordpilink.location;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;

/** Starts the feed after Android has booted and after the app was updated. */
public final class BootReceiver extends BroadcastReceiver {
    @Override
    public void onReceive(Context context, Intent intent) {
        String action = intent.getAction();
        if (Intent.ACTION_BOOT_COMPLETED.equals(action)
                || Intent.ACTION_MY_PACKAGE_REPLACED.equals(action)) {
            Modern.startForegroundService(context, new Intent(context, FeedService.class));
        }
    }
}
