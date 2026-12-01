package com.fengli.beayy;

import android.app.AppOpsManager;
import android.app.usage.UsageEvents;
import android.app.usage.UsageStats;
import android.app.usage.UsageStatsManager;
import android.content.Context;
import android.content.pm.ApplicationInfo;
import android.content.pm.PackageManager;
import android.os.Process;

import org.json.JSONArray;
import org.json.JSONException;
import org.json.JSONObject;

import java.text.SimpleDateFormat;
import java.util.Date;
import java.util.HashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.TimeZone;

/**
 * 安卓这边的采集：切到哪个 app、屏幕亮灭、解锁。
 * 只用系统给的 UsageEvents —— 不读界面文字、不读输入法、不读通知内容。
 * 写出来的事件名和字段跟电脑那边完全一样（app.activated / presence / heartbeat / screen.*），
 * 所以日总结、时长表、日历这些不用为手机单独写一套。
 * 前提是「使用情况访问」权限（PACKAGE_USAGE_STATS），要在系统设置里手点授予。
 */
public final class Usage {
    /** 第一次只看最近一分钟，不把历史倒灌进来 */
    private static final long FIRST_LOOKBACK = 60_000L;
    /** 心跳间隔，和电脑一样一分钟 */
    private static final long BEAT_EVERY = 60_000L;

    private final Context ctx;
    private final UsageStatsManager usm;
    private final Map<String, String> labels = new HashMap<>();
    private final SimpleDateFormat iso;

    private long cursor;
    private String front;          // 当前前台包名
    private boolean screenOn = true;
    private boolean unlocked = true;
    private long screenOffAt = 0;
    private boolean active = true; // 上次写进日志的「在不在」
    private long lastBeat = 0;

    Usage(Context c) {
        ctx = c.getApplicationContext();
        usm = (UsageStatsManager) ctx.getSystemService(Context.USAGE_STATS_SERVICE);
        iso = new SimpleDateFormat("yyyy-MM-dd'T'HH:mm:ss.SSS'Z'", Locale.US);
        iso.setTimeZone(TimeZone.getTimeZone("UTC"));
        cursor = System.currentTimeMillis() - FIRST_LOOKBACK;
    }

    /** 有没有「使用情况访问」权限 */
    boolean allowed() {
        try {
            AppOpsManager ops = (AppOpsManager) ctx.getSystemService(Context.APP_OPS_SERVICE);
            int mode = ops.checkOpNoThrow(AppOpsManager.OPSTR_GET_USAGE_STATS, Process.myUid(), ctx.getPackageName());
            if (mode != AppOpsManager.MODE_ALLOWED) {
                android.util.Log.i("beayy", "使用情况访问没给（mode=" + mode + "）");
            }
            return mode == AppOpsManager.MODE_ALLOWED;
        } catch (Throwable e) {
            return false;
        }
    }

    boolean isActive() { return screenOn && unlocked; }

    String frontLabel() { return front == null ? "" : label(front); }

    /**
     * 读一次：上次读到现在系统里发生过的事件，转成电脑那套事件。
     * 时间戳全用系统给的原始时刻，所以就算被系统压着延迟了几分钟才轮到这里，落盘的时间轴还是准的。
     */
    JSONArray drain(long now) throws JSONException {
        JSONArray out = new JSONArray();
        if (!allowed()) return out;
        if (front == null) guessFront(now, out);
        UsageEvents ev = usm.queryEvents(Math.max(0, cursor - 2000), now);
        UsageEvents.Event e = new UsageEvents.Event();
        while (ev.hasNextEvent()) {
            ev.getNextEvent(e);
            long t = e.getTimeStamp();
            String pkg = e.getPackageName();
            switch (e.getEventType()) {
                case UsageEvents.Event.ACTIVITY_RESUMED: // 1，老版本叫 MOVE_TO_FOREGROUND
                    if (pkg == null || pkg.equals(ctx.getPackageName()) || pkg.equals(front)) break;
                    front = pkg;
                    out.put(appEvent("app.activated", t, pkg));
                    break;
                case UsageEvents.Event.SCREEN_INTERACTIVE: // 15
                    screenOn = true;
                    out.put(simple("screen.wake", t));
                    break;
                case UsageEvents.Event.SCREEN_NON_INTERACTIVE: // 16
                    screenOn = false;
                    screenOffAt = t;
                    out.put(simple("screen.sleep", t));
                    break;
                case UsageEvents.Event.KEYGUARD_SHOWN: // 17（API 28 起才有，老系统上就是不出现）
                    unlocked = false;
                    out.put(simple("screen.locked", t));
                    break;
                case UsageEvents.Event.KEYGUARD_HIDDEN: // 18
                    unlocked = true;
                    out.put(simple("screen.unlocked", t));
                    break;
                default:
                    break;
            }
        }
        cursor = now;

        // 在不在：屏幕亮着并且解锁才算「在手机前」。状态一变就写一条 presence（和电脑同字段）
        boolean nowActive = isActive();
        if (nowActive != active) {
            active = nowActive;
            JSONObject f = new JSONObject();
            f.put("state", nowActive ? "active" : "idle");
            f.put("idle_seconds", idleSeconds(now));
            out.put(event("presence", now, f));
            lastBeat = 0; // 刚变了状态，心跳马上补一条
        }
        // 心跳：一分钟一条，带上当前前台 app。时长表在没切 app 的时候靠它兜底
        if (now - lastBeat >= BEAT_EVERY) {
            lastBeat = now;
            JSONObject f = new JSONObject();
            f.put("state", active ? "active" : "idle");
            f.put("idle_seconds", idleSeconds(now));
            if (front != null) {
                f.put("app_name", label(front));
                f.put("bundle_id", front);
                f.put("pid", 0);
                f.put("window_title", "");
            }
            out.put(event("heartbeat", now, f));
        }
        return out;
    }

    /** 刚启动时不知道前台是谁：从系统统计里挑最近用过的那个，补一条 app.activated */
    private void guessFront(long now, JSONArray out) {
        try {
            List<UsageStats> list = usm.queryUsageStats(UsageStatsManager.INTERVAL_DAILY, now - 6 * 3600_000L, now);
            long best = 0;
            String pkg = null;
            for (UsageStats s : list) {
                if (s.getLastTimeUsed() > best && !s.getPackageName().equals(ctx.getPackageName())) {
                    best = s.getLastTimeUsed();
                    pkg = s.getPackageName();
                }
            }
            if (pkg != null) {
                front = pkg;
                out.put(appEvent("app.activated", Math.max(cursor, best), pkg));
            }
        } catch (Throwable ignored) {}
    }

    private long idleSeconds(long now) {
        if (screenOn && unlocked) return 0;
        if (screenOffAt <= 0) return 0;
        return Math.max(0, (now - screenOffAt) / 1000);
    }

    private JSONObject appEvent(String type, long at, String pkg) throws JSONException {
        JSONObject f = new JSONObject();
        f.put("app_name", label(pkg));
        f.put("bundle_id", pkg);
        f.put("pid", 0);
        f.put("window_title", "");
        return event(type, at, f);
    }

    private JSONObject simple(String type, long at) throws JSONException {
        return event(type, at, new JSONObject());
    }

    private JSONObject event(String type, long at, JSONObject fields) throws JSONException {
        JSONObject o = new JSONObject();
        o.put("type", type);
        o.put("at", iso.format(new Date(at)));
        o.put("fields", fields);
        return o;
    }

    /** 包名 → 应用名（写「微信」而不是 com.tencent.mm），查一次记着 */
    private String label(String pkg) {
        String l = labels.get(pkg);
        if (l != null) return l;
        String name = pkg;
        try {
            PackageManager pm = ctx.getPackageManager();
            ApplicationInfo ai = pm.getApplicationInfo(pkg, 0);
            CharSequence cs = pm.getApplicationLabel(ai);
            if (cs != null && cs.length() > 0) name = cs.toString();
        } catch (Throwable ignored) {}
        labels.put(pkg, name);
        return name;
    }
}