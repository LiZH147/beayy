// 安卓外壳注入的补丁：让网页以为自己在 Tauri 里跑。
// 网页那边所有取数都走 window.__TAURI__.core.invoke(cmd, args)，这里把它接到 Java 的桥上：
// invoke → BeayyNative.call(cmd, argsJson, id) → Rust 里那个 dispatch → 回来调 __beayyResolve(id, payload)。
(function () {
  if (window.__TAURI__) return;
  var seq = 0;
  var pending = {};

  // 外壳拿到 Rust 的 {"ok":…} / {"err":…} 后从这里回来
  window.__beayyResolve = function (id, payload) {
    var p = pending[id];
    if (!p) return;
    delete pending[id];
    var r;
    try {
      r = JSON.parse(payload);
    } catch (e) {
      p.reject("外壳返回的不是 JSON：" + payload);
      return;
    }
    if (r && Object.prototype.hasOwnProperty.call(r, "err")) p.reject(r.err);
    else p.resolve(r ? r.ok : null);
  };

  // 这几件事 Rust 那边够不着（要开系统设置、要退出 app），交给外壳做
  var ACTIONS = { open_permission: "permission", open_data_dir: "settings", quit_app: "quit" };

  function invoke(cmd, args) {
    if (ACTIONS[cmd]) {
      try { window.BeayyNative.open(ACTIONS[cmd], JSON.stringify(args || {})); } catch (e) {}
      return Promise.resolve(null);
    }
    return new Promise(function (resolve, reject) {
      var id = "c" + (++seq);
      pending[id] = { resolve: resolve, reject: reject };
      try {
        window.BeayyNative.call(cmd, JSON.stringify(args || {}), id);
      } catch (e) {
        delete pending[id];
        reject(String(e));
      }
    });
  }

  window.__TAURI__ = {
    core: { invoke: invoke, convertFileSrc: function (p) { return p; } },
    // 电脑版用不上事件通道；这里给个空实现，网页调到也不会崩
    event: {
      listen: function () { return Promise.resolve(function () {}); },
      once: function () { return Promise.resolve(function () {}); },
      emit: function () { return Promise.resolve(); }
    }
  };

  var root = document.documentElement;
  root.classList.add("is-tauri");
  root.dataset.platform = "android";
})();