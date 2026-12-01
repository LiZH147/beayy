package com.fengli.beayy;

import android.Manifest;
import android.annotation.SuppressLint;
import android.app.Activity;
import android.app.AlertDialog;
import android.content.Intent;
import android.content.pm.PackageManager;
import android.graphics.Color;
import android.net.Uri;
import android.os.Build;
import android.os.Bundle;
import android.provider.Settings;
import android.view.View;
import android.view.ViewGroup;
import android.webkit.WebSettings;
import android.webkit.WebView;
import android.util.Log;
import android.webkit.ConsoleMessage;
import android.webkit.WebChromeClient;
import android.webkit.WebResourceError;
import android.webkit.WebResourceRequest;
import android.webkit.WebViewClient;

/** 主界面：一个 WebView 装同一套 ui/，取数全部经 Bridge 进 Rust */
public final class MainActivity extends Activity {
    private WebView web;
    private Assets assets;
    private Usage usage;
    private boolean askedUsage;

    @SuppressLint({"SetJavaScriptEnabled", "AddJavascriptInterface"})
    @Override
    protected void onCreate(Bundle st) {
        super.onCreate(st);
        usage = new Usage(this);

        web = new WebView(this);
        WebSettings s = web.getSettings();
        s.setJavaScriptEnabled(true);
        s.setDomStorageEnabled(true);
        s.setDatabaseEnabled(true);
        s.setSupportZoom(false);
        s.setBuiltInZoomControls(false);
        s.setMediaPlaybackRequiresUserGesture(true);
        s.setMixedContentMode(WebSettings.MIXED_CONTENT_NEVER_ALLOW);
        web.setBackgroundColor(Color.TRANSPARENT);
        web.addJavascriptInterface(new Bridge(this, web), "BeayyNative");
        // 开远程调试：电脑上 adb forward 之后能看 DOM 和 console（自己用，不影响功能）
        WebView.setWebContentsDebuggingEnabled(true);
        // 出问题时得能看见：加载失败的原因、页面 console 里说了什么，都打到 logcat（tag=beayy）
        web.setWebViewClient(new WebDiag());
        web.setWebChromeClient(new ConsoleLog());
        web.setLayoutParams(new ViewGroup.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT,
                                                      ViewGroup.LayoutParams.MATCH_PARENT));

        try {
            assets = new Assets(getAssets());
        } catch (Throwable e) {
            throw new RuntimeException("本地资源服务起不来", e);
        }
        setContentView(web);
        web.loadUrl(assets.base() + "index.html");

        askNotifications();
    }

    @Override
    protected void onResume() {
        super.onResume();
        // 从系统设置回来（刚授予「使用情况访问」）就接上采集；没授权只问一次，别每次切回来都弹
        boolean ok = usage.allowed();
        Log.i("beayy", "onResume：有采集权限=" + ok);
        if (ok) {
            Recorder.start(this);
            return;
        }
        if (!askedUsage) {
            askedUsage = true;
            checkUsage();
        }
    }

    @Override
    public void onBackPressed() {
        if (web != null && web.canGoBack()) web.goBack(); else super.onBackPressed();
    }

    /** 页面要的动作：开权限设置、开应用详情、退出。都在主线程上做 */
    void onAction(String what, String args) {
        runOnUiThread(() -> {
            try {
                switch (what) {
                    case "permission":
                        startActivity(new Intent(Settings.ACTION_USAGE_ACCESS_SETTINGS,
                            Uri.parse("package:" + getPackageName())));
                        break;
                    case "settings":
                        startActivity(new Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                            Uri.parse("package:" + getPackageName())));
                        break;
                    case "battery":
                        // 安卓的省电策略会把前台服务也掐掉，提示用户给本应用关掉电池优化
                        startActivity(new Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS));
                        break;
                    case "quit":
                        Recorder.stop(this);
                        finish();
                        break;
                    default:
                        break;
                }
            } catch (Throwable e) {
                try { startActivity(new Intent(Settings.ACTION_SETTINGS)); } catch (Throwable ignored) {}
            }
        });
    }

    /** 通知权限（安卓 13 起要问）：没有也能记录，只是那条常驻通知不显示，前台服务容易被系统掐 */
    private void askNotifications() {
        if (Build.VERSION.SDK_INT < 33) return;
        if (checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED) return;
        requestPermissions(new String[] { Manifest.permission.POST_NOTIFICATIONS }, 1);
    }

    /** 缺「使用情况访问」就提示去开：这是安卓上唯一能读到「用了哪个 app」的口子 */
    private void checkUsage() {
        if (usage.allowed()) return;
        new AlertDialog.Builder(this)
            .setTitle("还差一个权限")
            .setMessage("Beayy 要读「使用情况访问」才知道这段时间在用哪个 app（只读应用名和时长，不读内容）。\n\n去设置里找到 Beayy，打开开关再回来。")
            .setPositiveButton("去开启", (d, w) -> {
                try {
                    startActivity(new Intent(Settings.ACTION_USAGE_ACCESS_SETTINGS,
                        Uri.parse("package:" + getPackageName())));
                } catch (Throwable e) {
                    startActivity(new Intent(Settings.ACTION_SETTINGS));
                }
            })
            .setNegativeButton("先不", null)
            .show();
    }

    /** 诊断用：加载完成/失败都记一笔，出问题看 logcat（tag=beayy） */
    static final class WebDiag extends WebViewClient {
        @Override
        public void onPageFinished(WebView v, String url) {
            Log.i("beayy", "页面加载完：" + url);
        }

        @Override
        public void onReceivedError(WebView v, WebResourceRequest req, WebResourceError err) {
            if (req.isForMainFrame()) {
                Log.e("beayy", "主页面加载失败：" + req.getUrl() + " code=" + err.getErrorCode() + " " + err.getDescription());
            }
        }

        @Override
        @SuppressWarnings("deprecation")
        public void onReceivedError(WebView v, int code, String desc, String url) {
            Log.e("beayy", "主页面加载失败（旧接口）：" + url + " code=" + code + " " + desc);
        }
    }

    /** 诊断用：网页 console 的输出转进 logcat */
    static final class ConsoleLog extends WebChromeClient {
        @Override
        public boolean onConsoleMessage(ConsoleMessage m) {
            Log.i("beayy", "页面 console：" + m.message() + " @" + m.sourceId() + ":" + m.lineNumber());
            return true;
        }
    }
}