package com.fengli.beayy;

import android.webkit.JavascriptInterface;
import android.webkit.WebView;

import org.json.JSONObject;

/**
 * 网页 ↔ Rust 的桥。网页那边 window.__TAURI__.core.invoke(cmd, args) 最终落到 call()。
 * 返回值不是直接返回的（Rust 可能跑几秒），而是回到网页里调 window.__beayyResolve(id, payload)。
 */
public final class Bridge {
    private final MainActivity act;
    private final WebView web;

    Bridge(MainActivity act, WebView web) {
        this.act = act;
        this.web = web;
    }

    @JavascriptInterface
    public void call(String cmd, String args, String id) {
        final String a = (args == null || args.isEmpty()) ? "{}" : args;
        Runnable job = () -> {
            String out;
            try {
                out = Native.call(cmd, a);
            } catch (Throwable e) {
                out = "{\"err\":" + JSONObject.quote(String.valueOf(e)) + "}";
            }
            final String payload = out;
            web.post(() -> web.evaluateJavascript(
                "window.__beayyResolve(" + JSONObject.quote(id) + "," + JSONObject.quote(payload) + ")", null));
        };
        (cmd.startsWith("sync_") ? Native.SLOW : Native.FAST).execute(job);
    }

    /** 页面要「打开系统设置」「退出」这类动作：这些得由外壳来做，Rust 那边够不着 */
    @JavascriptInterface
    public void open(String what, String args) {
        if (act != null) act.onAction(what, args);
    }

    /** 网页写了什么（出错、同步进度）记一笔，排查用 */
    @JavascriptInterface
    public void log(String text) {
        try { Native.FAST.execute(() -> Native.call("web_log", "{\"text\":" + JSONObject.quote(text) + "}")); }
        catch (Throwable ignored) {}
    }
}