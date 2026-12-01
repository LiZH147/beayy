package com.fengli.beayy;

import android.content.res.AssetManager;

import java.io.ByteArrayOutputStream;
import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.net.InetAddress;
import java.net.ServerSocket;
import java.net.Socket;
import java.net.URLDecoder;
import java.nio.charset.StandardCharsets;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;

/**
 * 把 assets/ui 用一个只监听 127.0.0.1 的小 HTTP 服务端出来给 WebView 用。
 * 为什么不用 file://：file:// 下 localStorage 是不透明的源、fetch 不能读文件、某些 API 直接不可用；
 * 走 http://127.0.0.1:<随机端口> 就是正经源，网页那边和在电脑上跑没差别。
 * 只读、只服务 assets/ui 下的文件，别的路径一律 404。
 */
public final class Assets {
    /** 注入到 index.html 里，让网页以为自己在 Tauri 里（见 assets/ui/shim.js） */
    private static final String SHIM = "<script src=\"shim.js\"></script>";

    private final AssetManager am;
    private final ServerSocket server;
    private final ExecutorService pool = Executors.newFixedThreadPool(3);
    private final int port;

    Assets(AssetManager am) throws IOException {
        this.am = am;
        this.server = new ServerSocket(0, 8, InetAddress.getByName("127.0.0.1"));
        this.port = server.getLocalPort();
        Thread t = new Thread(this::loop, "beayy-assets");
        t.setDaemon(true);
        t.start();
    }

    String base() { return "http://127.0.0.1:" + port + "/"; }

    private void loop() {
        while (!server.isClosed()) {
            try {
                final Socket s = server.accept();
                pool.execute(() -> serve(s));
            } catch (IOException e) {
                return;
            }
        }
    }

    private void serve(Socket s) {
        try {
            s.setSoTimeout(8000); // 半截请求别把线程占死
            InputStream in = s.getInputStream();
            String head = head(in);
            if (head == null) { s.close(); return; }
            String[] parts = head.split(" ");
            String path = parts.length > 1 ? parts[1] : "/";
            int q = path.indexOf('?');
            if (q >= 0) path = path.substring(0, q);
            path = URLDecoder.decode(path, "UTF-8");
            if (path.equals("/")) path = "/index.html";
            if (path.contains("..")) { put(s, 400, "text/plain", "bad".getBytes(StandardCharsets.UTF_8)); return; }
            byte[] body;
            try {
                body = read("ui" + path);
            } catch (IOException e) {
                put(s, 404, "text/plain", "没有这个文件".getBytes(StandardCharsets.UTF_8));
                return;
            }
            if (path.endsWith("/index.html")) {
                String html = new String(body, StandardCharsets.UTF_8);
                int at = html.indexOf("<head>");
                if (at >= 0) {
                    html = html.substring(0, at + 6) + SHIM + html.substring(at + 6);
                    body = html.getBytes(StandardCharsets.UTF_8);
                }
            }
            put(s, 200, mime(path), body);
        } catch (Throwable ignored) {
        } finally {
            try { s.close(); } catch (IOException ignored) {}
        }
    }

    /**
     * 读请求头到空行（\r\n\r\n 或 \n\n）为止。
     * 注意：不能靠「连续两个 \n」判断——浏览器发的是 CRLF，\r 会把计数清零，
     * 那样循环只能等对端关连接，WebView 就会一直卡在加载中（踩过一次）。
     */
    private static String head(InputStream in) throws IOException {
        ByteArrayOutputStream b = new ByteArrayOutputStream();
        int c;
        while ((c = in.read()) >= 0) {
            b.write(c);
            byte[] x = b.toByteArray();
            int n = x.length;
            if (n >= 4 && x[n - 4] == '\r' && x[n - 3] == '\n' && x[n - 2] == '\r' && x[n - 1] == '\n') break;
            if (n >= 2 && x[n - 2] == '\n' && x[n - 1] == '\n') break;
            if (n > 8192) break;
        }
        return b.size() == 0 ? null : new String(b.toByteArray(), StandardCharsets.ISO_8859_1);
    }

    private byte[] read(String name) throws IOException {
        try (InputStream is = am.open(name)) {
            ByteArrayOutputStream b = new ByteArrayOutputStream();
            byte[] buf = new byte[16384];
            int n;
            while ((n = is.read(buf)) > 0) b.write(buf, 0, n);
            return b.toByteArray();
        }
    }

    private static void put(Socket s, int code, String type, byte[] body) {
        try {
            OutputStream o = s.getOutputStream();
            String head = "HTTP/1.1 " + code + (code == 200 ? " OK" : " ERR") + "\r\n"
                + "Content-Type: " + type + "\r\n"
                + "Content-Length: " + body.length + "\r\n"
                + "Cache-Control: no-store\r\n"
                + "Connection: close\r\n\r\n";
            o.write(head.getBytes(StandardCharsets.ISO_8859_1));
            o.write(body);
            o.flush();
        } catch (IOException ignored) {}
    }

    private static String mime(String path) {
        if (path.endsWith(".html")) return "text/html; charset=utf-8";
        if (path.endsWith(".js")) return "text/javascript; charset=utf-8";
        if (path.endsWith(".css")) return "text/css; charset=utf-8";
        if (path.endsWith(".json")) return "application/json; charset=utf-8";
        if (path.endsWith(".svg")) return "image/svg+xml";
        if (path.endsWith(".png")) return "image/png";
        if (path.endsWith(".jpg") || path.endsWith(".jpeg")) return "image/jpeg";
        if (path.endsWith(".woff2")) return "font/woff2";
        if (path.endsWith(".woff")) return "font/woff";
        if (path.endsWith(".ttf")) return "font/ttf";
        return "application/octet-stream";
    }
}