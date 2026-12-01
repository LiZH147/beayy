package com.fengli.beayy;

import android.app.Application;
import android.util.Log;

/** 进程一起床就把数据目录交给 Rust；之后任何命令都能直接用了 */
public final class BeayyApp extends Application {
    @Override
    public void onCreate() {
        super.onCreate();
        try {
            Native.init(getFilesDir().getAbsolutePath());
        } catch (Throwable e) {
            Log.e("beayy", "加载 libbeayy_mobile.so 失败", e);
        }
        // 机型报给 Rust：写一条 device.info 进自己的分段，同步到电脑后设备页/今天页就能显示型号
        try {
            org.json.JSONObject di = new org.json.JSONObject();
            di.put("brand", android.os.Build.BRAND);
            di.put("model", android.os.Build.MODEL);
            di.put("android", android.os.Build.VERSION.RELEASE);
            di.put("sdk", android.os.Build.VERSION.SDK_INT);
            final String json = di.toString();
            Native.FAST.execute(() -> {
                try {
                    Native.call("set_device_info", json);
                } catch (Throwable e) {
                    Log.w("beayy", "机型没报上去", e);
                }
            });
        } catch (Throwable e) {
            Log.w("beayy", "机型没报上去", e);
        }
    }
}