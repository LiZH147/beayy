package com.fengli.beayy;

import android.app.Notification;
import android.app.NotificationChannel;
import android.app.NotificationManager;
import android.app.PendingIntent;
import android.app.Service;
import android.content.Context;
import android.content.Intent;
import android.os.Build;
import android.os.IBinder;
import android.util.Log;

import org.json.JSONArray;
import org.json.JSONObject;

/**
 * 常驻的前台服务：隔一分钟把系统里的用量事件写进数据目录，每小时同步一轮。
 * 为什么非要前台服务：安卓的普通后台线程随时会被冻住/杀掉，只有挂着那条通知的前台服务能稳定跑。
 * 采集的只是「用了哪个 app 多久、屏幕亮灭」，不碰内容。
 */
public final class Recorder extends Service {
    private static final String CH = "beayy-record";
    private static final int NID = 1001;
    private static final String TAG = "beayy";
    /** 多久读一次。读的是系统侧的历史，所以这个间隔只影响多快落盘，不影响时间轴精度 */
    private static final long TICK = 60_000L;
    /** 多久同步一轮（和电脑版一样一小时） */
    private static final long SYNC_EVERY = 3600_000L;

    private volatile boolean running;
    private Thread worker;
    private Usage usage;
    private long lastSync;

    static void start(Context c) {
        Intent i = new Intent(c, Recorder.class);
        if (Build.VERSION.SDK_INT >= 26) c.startForegroundService(i); else c.startService(i);
    }

    static void stop(Context c) { c.stopService(new Intent(c, Recorder.class)); }

    @Override
    public void onCreate() {
        super.onCreate();
        usage = new Usage(this);
        channel();
    }

    @Override
    public int onStartCommand(Intent intent, int flags, int startId) {
        Log.i(TAG, "Recorder 启动");
        startForeground(NID, note(title(paused())));
        if (!running) {
            running = true;
            worker = new Thread(this::loop, "beayy-recorder");
            worker.start();
        }
        return START_STICKY;
    }

    @Override
    public void onDestroy() {
        running = false;
        if (worker != null) worker.interrupt();
        super.onDestroy();
    }

    @Override
    public IBinder onBind(Intent intent) { return null; }

    /** 页面上的「暂停」：标记在 Rust 那边（带恢复时刻），每轮问一次，暂停时什么都不写 */
    private boolean paused() {
        try {
            JSONObject r = new JSONObject(Native.call("get_status", "{}"));
            JSONObject o = r.optJSONObject("ok");
            return (o != null ? o : r).optBoolean("paused", false);
        } catch (Throwable e) {
            return false;
        }
    }

    private void loop() {
        while (running) {
            long now = System.currentTimeMillis();
            try {
                boolean paused = paused();
                if (!paused) {
                    JSONArray ev = usage.drain(now);
                    if (ev.length() > 0) {
                        JSONObject a = new JSONObject();
                        a.put("events", ev);
                        Native.call("record_events", a.toString());
                    }
                }
                pushState(paused);
                if (now - lastSync >= SYNC_EVERY) {
                    lastSync = now;
                    String r = Native.call("sync_now", "{}");
                    Log.i(TAG, "同步：" + r);
                }
            } catch (Throwable e) {
                Log.w(TAG, "记录出错", e);
            }
            try {
                Thread.sleep(TICK);
            } catch (InterruptedException e) {
                return;
            }
        }
    }

    /** 把「在不在记录、有没有用量权限、前台是谁」告诉 Rust，界面照这个显示 */
    private void pushState(boolean paused) {
        try {
            JSONObject perm = new JSONObject();
            perm.put("usage_access", usage.allowed());
            JSONObject s = new JSONObject();
            s.put("recording", running && !paused);
            s.put("paused", paused);
            s.put("permissions", perm);
            s.put("front", usage.frontLabel());
            Native.call("set_capture_state", s.toString());
        } catch (Throwable ignored) {}
    }

    private String title(boolean paused) {
        if (paused) return "Beayy 已暂停记录";
        if (!usage.allowed()) return "Beayy 缺「使用情况访问」权限，先到设置里打开";
        String f = usage.frontLabel();
        return f.isEmpty() ? "Beayy 正在记录" : "Beayy 正在记录 · " + f;
    }

    private void channel() {
        if (Build.VERSION.SDK_INT < 26) return;
        NotificationManager nm = (NotificationManager) getSystemService(NOTIFICATION_SERVICE);
        NotificationChannel c = new NotificationChannel(CH, "记录", NotificationManager.IMPORTANCE_LOW);
        c.setShowBadge(false);
        c.setSound(null, null);
        c.setVibrationPattern(null);
        nm.createNotificationChannel(c);
    }

    private Notification note(String text) {
        Intent open = new Intent(this, MainActivity.class);
        open.setFlags(Intent.FLAG_ACTIVITY_NEW_TASK | Intent.FLAG_ACTIVITY_CLEAR_TOP);
        PendingIntent pi = PendingIntent.getActivity(this, 0, open,
            Build.VERSION.SDK_INT >= 23 ? PendingIntent.FLAG_IMMUTABLE | PendingIntent.FLAG_UPDATE_CURRENT
                                          : PendingIntent.FLAG_UPDATE_CURRENT);
        Notification.Builder b = Build.VERSION.SDK_INT >= 26
            ? new Notification.Builder(this, CH)
            : new Notification.Builder(this);
        return b.setContentTitle(text)
            .setSmallIcon(android.R.drawable.ic_menu_recent_history)
            .setContentIntent(pi)
            .setOngoing(true)
            .build();
    }
}