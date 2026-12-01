package com.fengli.beayy;

import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

/**
 * Rust 那头的入口（libbeayy_mobile.so，函数见 mobile/src/lib.rs）。
 * 两个入口：init 把数据目录递过去；call 调命令，返回 {"ok":…} 或 {"err":…}。
 */
public final class Native {
    static { System.loadLibrary("beayy_mobile"); }

    /** 数据目录。安卓上 HOME 是 "/"，Rust 那边猜不出来，只能由这边告诉它（任何 call 之前调） */
    public static native void init(String dataDir);

    /** 调一个命令。会阻塞（联网的命令要几秒），所以只能在后台线程调 */
    public static native String call(String cmd, String argsJson);

    /** 快命令：状态、写事件、读列表。串行，避免网页连点把 EventLog 抢乱 */
    public static final ExecutorService FAST = Executors.newSingleThreadExecutor();

    /** 慢命令：同步（一轮几分钟）。单独一条线程，不挡住读数据 */
    public static final ExecutorService SLOW = Executors.newSingleThreadExecutor();

    private Native() {}
}