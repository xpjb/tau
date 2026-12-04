package app.tau.rust;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.content.pm.ServiceInfo;
import android.os.Build;
import android.os.IBinder;

/** Holds the QUIC connection alive only while phone-started turns run in the background,
 * and posts turn-completion / error notifications. */
public final class TauService extends Service {
    public static final String EXTRA_SESSION_ID = "session_id";
    private static final String CHANNEL_TURNS = "tau_turn_updates";
    private static final String CHANNEL_ACTIVE = "tau_active_turns";
    private static final int SERVICE_NOTIFICATION_ID = 1001;
    private static final int TURN_NOTIFICATION_ID = 2000;

    private static volatile boolean running = false;
    private static volatile int desiredCount = 0;

    @Override
    public IBinder onBind(Intent intent) {
        return null;
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        ensureChannels(this);
        int count = desiredCount;
        Notification notification = buildServiceNotification(this, Math.max(count, 1));
        if (Build.VERSION.SDK_INT >= 34) {
            startForeground(
                SERVICE_NOTIFICATION_ID,
                notification,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_REMOTE_MESSAGING
            );
        } else {
            startForeground(SERVICE_NOTIFICATION_ID, notification);
        }
        if (count <= 0) {
            running = false;
            stopForeground(STOP_FOREGROUND_REMOVE);
            stopSelf();
            return START_NOT_STICKY;
        }
        running = true;
        return START_NOT_STICKY;
    }

    @Override
    public void onDestroy() {
        running = false;
        super.onDestroy();
    }

    public static void ensureChannels(Context ctx) {
        NotificationManager nm = (NotificationManager) ctx.getSystemService(NOTIFICATION_SERVICE);
        if (nm == null) return;
        NotificationChannel turns = new NotificationChannel(
            CHANNEL_TURNS,
            "Turn updates",
            NotificationManager.IMPORTANCE_HIGH
        );
        turns.setDescription("Notifications when a phone-started turn finishes or fails");
        nm.createNotificationChannel(turns);

        NotificationChannel active = new NotificationChannel(
            CHANNEL_ACTIVE,
            "Running turns",
            NotificationManager.IMPORTANCE_LOW
        );
        active.setDescription("Keeps Tau connected while a turn runs in the background");
        active.setShowBadge(false);
        nm.createNotificationChannel(active);
    }

    public static void syncService(Context ctx, int activeCount, boolean canStartForeground) {
        desiredCount = Math.max(0, activeCount);
        ensureChannels(ctx);
        if (desiredCount <= 0) {
            if (running) {
                running = false;
                try {
                    ctx.stopService(new Intent(ctx, TauService.class));
                } catch (Exception ignored) {}
            }
            return;
        }
        if (running) {
            NotificationManager nm = (NotificationManager) ctx.getSystemService(NOTIFICATION_SERVICE);
            if (nm != null) {
                try {
                    nm.notify(SERVICE_NOTIFICATION_ID, buildServiceNotification(ctx, desiredCount));
                } catch (Exception ignored) {}
            }
        } else if (canStartForeground) {
            try {
                ctx.startForegroundService(new Intent(ctx, TauService.class));
            } catch (Exception ignored) {}
        }
    }

    public static void postTurnNotification(
        Context ctx,
        String sessionId,
        String title,
        String body,
        boolean isError
    ) {
        if (Build.VERSION.SDK_INT >= 33
                && ctx.checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS)
                    != PackageManager.PERMISSION_GRANTED) {
            return;
        }
        ensureChannels(ctx);
        NotificationManager nm = (NotificationManager) ctx.getSystemService(NOTIFICATION_SERVICE);
        if (nm == null) return;

        Intent launch = new Intent(ctx, MainActivity.class);
        launch.putExtra(EXTRA_SESSION_ID, sessionId);
        launch.setFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP | Intent.FLAG_ACTIVITY_CLEAR_TOP);
        PendingIntent pending = PendingIntent.getActivity(
            ctx,
            sessionId.hashCode(),
            launch,
            PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE
        );

        Notification notification = new Notification.Builder(ctx, CHANNEL_TURNS)
            .setSmallIcon(smallIcon(ctx))
            .setContentTitle(title)
            .setContentText(body)
            .setStyle(new Notification.BigTextStyle().bigText(body))
            .setAutoCancel(true)
            .setContentIntent(pending)
            .setCategory(isError ? Notification.CATEGORY_ERROR : Notification.CATEGORY_MESSAGE)
            .setColor(isError ? 0xFFE06C75 : 0xFF67D4FF)
            .build();
        try {
            nm.notify(sessionId, TURN_NOTIFICATION_ID, notification);
        } catch (Exception ignored) {}
    }

    public static void cancelTurnNotification(Context ctx, String sessionId) {
        NotificationManager nm = (NotificationManager) ctx.getSystemService(NOTIFICATION_SERVICE);
        if (nm != null) {
            nm.cancel(sessionId, TURN_NOTIFICATION_ID);
        }
    }

    private static Notification buildServiceNotification(Context ctx, int count) {
        Intent launch = new Intent(ctx, MainActivity.class);
        launch.setFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP | Intent.FLAG_ACTIVITY_CLEAR_TOP);
        PendingIntent pending = PendingIntent.getActivity(
            ctx,
            0,
            launch,
            PendingIntent.FLAG_UPDATE_CURRENT | PendingIntent.FLAG_IMMUTABLE
        );
        CharSequence appLabel = ctx.getApplicationInfo().loadLabel(ctx.getPackageManager());
        String status = count == 1 ? "1 turn running" : count + " turns running";
        return new Notification.Builder(ctx, CHANNEL_ACTIVE)
            .setSmallIcon(smallIcon(ctx))
            .setContentTitle(appLabel)
            .setContentText(status)
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setContentIntent(pending)
            .setCategory(Notification.CATEGORY_SERVICE)
            .setColor(0xFF67D4FF)
            .build();
    }

    private static int smallIcon(Context ctx) {
        int id = ctx.getResources().getIdentifier("ic_notification", "drawable", ctx.getPackageName());
        if (id != 0) return id;
        int fallback = ctx.getResources().getIdentifier("icon", "drawable", ctx.getPackageName());
        return fallback != 0 ? fallback : android.R.drawable.stat_notify_chat;
    }
}
