package com.fengli.beayy;

import android.content.BroadcastReceiver;
import android.content.Context;
import android.content.Intent;

/** 开机自启：手机重启后采集要接上，不然那天就是空白 */
public final class Boot extends BroadcastReceiver {
    @Override
    public void onReceive(Context c, Intent intent) {
        if (Intent.ACTION_BOOT_COMPLETED.equals(intent.getAction())) Recorder.start(c);
    }
}