"use strict";
const $ = (id) => document.getElementById(id),
  post = (v) => window.ipc.postMessage(JSON.stringify(v));
const ico = (k) => '<svg><use href="#' + k + '"/></svg>',
  esc = (s) =>
    String(s).replace(
      /[<>&"']/g,
      (x) => ({ "<": "&lt;", ">": "&gt;", "&": "&amp;", '"': "&quot;", "'": "&#39;" })[x],
    );
function protocolName(kind) {
  const names = {
    WS: "VLESS · WS + TLS",
    REALITY: "VLESS · REALITY",
    HY2: "Hysteria2",
    Trojan: "Trojan",
    SS: "Shadowsocks",
    VMess: "VMess",
  };
  return Object.hasOwn(names, kind) ? names[kind] : kind;
}
let nodes = [],
  results = new Map(),
  inFlight = new Map(),
  selected = new Set(),
  scope = [],
  mode = "smart",
  running = false,
  loading = true,
  sortBy = "ms",
  asc = true,
  stage = "",
  began = 0,
  goal = 0,
  drawQueued = false,
  cores = 0;
const modes = { smart: "智能优选", latency: "真连接", full: "全量采样", reference: "调度对照" };
const band = (t) => (t <= 150 ? "fast" : t <= 300 ? "mid" : "slow");
const secs = (ms) => (ms / 1000).toFixed(2) + " 秒";
const mb = (n) => (n / 1048576).toFixed(2) + " MiB";
const text = (id, t) => ($(id).textContent = t);
const shownError = (msg) => {
  $("warning").hidden = !msg;
  text("warning", msg || "");
};
function say(status, stamp) {
  text("status", status);
  text("stamp", stamp);
}
function clearState() {
  results.clear();
  inFlight.clear();
  scope = [];
  stage = "";
  cores = 0;
  goal = 0;
  text("elapsed", "尚未运行");
  $("progress").style.width = "0%";
}
function load() {
  loading = true;
  selected.clear();
  nodes = [];
  clearState();
  shownError("");
  say("正在读取", "正在加载本地配置");
  text("source", "读取中");
  draw();
  post({ action: "load" });
}
function run(ids) {
  if (!nodes.length || running || loading || busy) return;
  const keys = (ids || (selected.size ? [...selected] : nodes.map((n) => n.id))).filter((id) => !nodes[id]?.note);
  if (!keys.length) return;
  shownError("");
  running = true;
  clearState();
  scope = keys;
  began = performance.now();
  stage = "boot";
  $("filter").value = "all";
  $("query").value = "";
  document.querySelector(".scroll").scrollTop = 0;
  say("启动内核", modes[mode]);
  draw();
  post({ action: "run", mode, ids: keys });
}
function finish(v, saved) {
  running = false;
  stage = "";
  cores = v.cores;
  inFlight.clear();
  results = new Map(v.rows.map((r) => [r.id, r]));
  scope = [...results.keys()];
  if (saved && ["full", "latency", "smart"].includes(v.mode)) mode = v.mode;
  let time = new Date(v.time * 1000),
    stamp = time.toLocaleTimeString("zh-CN", { hour12: false });
  if (time.toDateString() !== new Date().toDateString())
    stamp = time.toLocaleDateString("zh-CN") + " " + stamp;
  say(saved ? "上次结果" : "测试完成", modes[v.mode] + "  ·  " + stamp + "  ·  " + secs(v.elapsed));
  text("elapsed", "耗时 " + secs(v.elapsed));
  $("progress").style.width = "0%";
  if (v.unsaved) shownError("本次结果未能写入本地历史。");
  draw();
}
window.receive = (v) => {
  if (deskEvent(v)) return;
  switch (v.type) {
    case "catalog":
      if (page() === "setup") {
        $("firstURL").value = $("firstPath").value = "";
        document.body.dataset.page = "home";
      }
      loading = false;
      const same = currentKey === v.key && nodes.length > 0;
      nodes = v.items;
      if (same) {
        syncDesk(v);
        draw();
        return;
      }
      selected.clear();
      $("filter").value = "all";
      $("query").value = "";
      syncDesk(v);
      clearState();

      if (v.last) {
        finish(v.last, true);
        return;
      }
      say("准备就绪", "选择模式开始测速");
      draw();
      return;
    case "start":
      return;
    case "phase":
      stage = v.stage;
      if (v.cores) cores = v.cores;
      goal = v.count || 0;
      break;
    case "busy":
      inFlight.set(v.id, v.stage);
      break;
    case "row":
      inFlight.delete(v.data.id);
      results.set(v.data.id, v.data);
      break;
    case "done":
      finish(v, false);
      return;
    case "stopped":
      running = false;
      inFlight.clear();
      say("已停止", "已保留本轮完成的项目");
      text("elapsed", "耗时 " + secs(performance.now() - began));
      $("progress").style.width = "0%";
      draw();
      return;
    case "error":
      if (page() === "setup") {
        setupState("failed", v.message);
        $("retrySetup").onclick = load;
      }
      loading = false;
      running = false;
      inFlight.clear();
      shownError(v.message);
      say("测试未完成", "检查配置后重试");
      deskBusy(false);
      if (!nodes.length) text("source", "未连接");
      $("progress").style.width = "0%";
      draw();
      return;
  }
  requestDraw();
};
function requestDraw() {
  if (drawQueued) return;
  drawQueued = true;
  setTimeout(() => {
    drawQueued = false;
    draw();
  }, 80);
}
function label(id) {
  const r = results.get(id);
  if (inFlight.has(id)) return ["busy", inFlight.get(id) === "ping" ? "测延迟" : "采样中"];
  if (!r) return running && scope.includes(id) ? ["", "等待中"] : ["", "未测试"];
  if (r.error) return ["error", r.error];
  return ["ok", r.download ? "已完成" : "可用"];
}
function filtered() {
  const q = $("query").value.trim().toLowerCase(),
    f = $("filter").value;
  const rows = nodes.filter((n) => {
    const r = results.get(n.id);
    return (
      (!q ||
        (q === "ss"
          ? n.kind === "SS" || n.name.toLowerCase().includes(q)
          : [n.name, n.source, n.kind, parts(n)[0], protocolName(n.kind)].join(" ").toLowerCase().includes(q))) &&
      (f === "all" ||
        (f === "ok" && r?.ms != null) ||
        (f === "speed" && r?.speed != null) ||
        (f === "error" && r?.error) ||
        (f === "failed" && r && !r.ms) ||
        (f === "untested" && !r))
    );
  });
  const value = (n) =>
    sortBy === "status"
      ? label(n.id)[1]
      : sortBy === "kind" || sortBy === "name"
        ? n[sortBy]
        : results.get(n.id)?.[sortBy];
  if (!running || sortBy === "name" || sortBy === "kind")
    rows.sort((a, b) => {
      let x = value(a),
        y = value(b);
      if (x == null || y == null) return x == null ? (y == null ? a.id - b.id : 1) : -1;
      return (
        (asc ? 1 : -1) * (typeof x === "string" ? x.localeCompare(y, "zh-CN", { numeric: true }) : x - y) ||
        a.id - b.id
      );
    });
  if (page() === "home" && !running)
    rows.sort((a, b) => Number(b.active) - Number(a.active) || Number(a.note) - Number(b.note));
  return rows;
}
function parts(n) {
  const flag = n.name.match(/[\u{1f1e6}-\u{1f1ff}]{2}/u)?.[0] || "";
  const code = flag
    ? Array.from(flag, (x) => String.fromCharCode(x.codePointAt(0) - 0x1f1e6 + 65)).join("")
    : n.note
      ? "i"
      : String(n.id + 1).padStart(2, "0");
  return [code, n.name.replace(flag, "").trim() || n.name];
}
function draw() {
  const rows = [...results.values()],
    ok = rows.filter((r) => r.ms != null).sort((a, b) => a.ms - b.ms),
    k = ok.length,
    done = rows.filter((r) => r.download).length,
    speeds = rows.filter((r) => r.speed != null),
    best = Math.max(0, ...speeds.map((x) => x.speed)),
    total = scope.length || nodes.length;
  const sampled = rows.reduce((sum, r) => sum + (r.bytes || 0), 0);
  text("usable", results.size || running ? k : "—");
  text("denom", "/ " + total);
  text("median", k ? Math.round((ok[Math.floor(k / 2)].ms + ok[Math.floor((k - 1) / 2)].ms) / 2) : "—");
  text("peak", best ? best.toFixed(2) : "—");
  text("range", k ? ok[0].ms + " – " + ok[k - 1].ms + " ms" : "");
  const colors = { fast: "#50dabc", mid: "#74bcfc", slow: "#ffc174" },
    top = ok.at(-1)?.ms;
  $("bars").innerHTML = k
    ? ok
        .map(
          (r) =>
            '<b style="--color:' +
            colors[band(r.ms)] +
            ";height:" +
            Math.max(6, (100 * r.ms) / top) +
            '%" title="' +
            esc(nodes[r.id]?.name || "") +
            " · " +
            r.ms +
            ' ms"></b>',
        )
        .join("")
    : "<em>" + (running ? "正在测量…" : "等待测试数据") + "</em>";
  text(
    "sample",
    page() === "home" && desk?.smart
      ? "实时故障感知　主节点 2 秒 · 热备 10 秒"
      : (cores ? cores + " 个测速内核　" : "") +
          (done || goal
            ? "采样成功 " + speeds.length + " / " + (goal || done) + "　已收 " + mb(sampled)
            : k
              ? "已测 " + rows.length + " 条"
              : ""),
  );
  if (running) {
    const p = stage === "speed",
      num = p ? done : rows.length,
      end = p ? goal : scope.length;
    say(
      p ? "下载采样" : stage === "boot" ? "启动内核" : "测真延迟",
      modes[mode] + "  ·  " + num + " / " + end,
    );
    const a = mode === "latency" ? 1 : 0.36;
    $("progress").style.width =
      100 * (p ? a + ((1 - a) * num) / Math.max(1, end) : (a * num) / Math.max(1, end)) + "%";
  }
  document.querySelectorAll("[data-mode]").forEach((b) => {
    b.disabled = running;
    b.classList.toggle("active", mode === b.dataset.mode);
    b.setAttribute("aria-pressed", String(mode === b.dataset.mode));
  });
  $("load").disabled = running || loading || busy;
  const n = selected.size || nodes.length;
  text(
    "hint",
    running
      ? "正在测试 " + scope.length + " 条"
      : mode === "latency"
        ? "每条请求两次 · 不测下载"
        : mode === "smart"
          ? "优选前 " + Math.min(10, n) + " 条 · 每条 1 MiB"
          : "每条 1 MiB · 最多 " + n + " MiB",
  );
  $("go").disabled = !nodes.length || loading || busy || stage === "stopping";
  $("go").classList.toggle("stop", running);
  $("go").innerHTML = running
    ? ico("square") + "停止测试"
    : ico("play") + (selected.size ? "测试选中 (" + selected.size + ")" : "开始测速");
  $("clear").hidden = !selected.size;
  $("clear").disabled = running;
  text("clear", "清除所选 · " + selected.size);
  document.querySelectorAll("th[data-sort]").forEach((th) => {
    if (th.dataset.sort === sortBy) th.dataset.dir = asc ? "asc" : "desc";
    else delete th.dataset.dir;
  });
  const list = filtered();
  text("num", list.length);
  const cnt = list.filter((n) => selected.has(n.id)).length;
  $("pick").checked = cnt > 0 && cnt === list.length;
  $("pick").indeterminate = cnt > 0 && cnt < list.length;
  $("pick").disabled = running || !list.length;
  const missing = '<span class="missing">—</span>';
  $("body").innerHTML = list
    .map((n, index) => {
      const r = results.get(n.id),
        [cls, status] = label(n.id),
        [code, name] = parts(n),
        chosen = selected.has(n.id);
      const delay = r?.ms
        ? '<span class="lat ' + band(r.ms) + '">' + r.ms + "<small>ms</small></span>"
        : missing;
      const speed = r?.speed
        ? '<div class="rate"><div class="meter"><span style="width:' +
          (100 * r.speed) / best +
          '%"></span></div><span>' +
          r.speed.toFixed(2) +
          "<small>MB/s</small></span></div>"
        : missing;
      return (
        '<tr class="' +
        ((chosen ? "chosen" : "") + (n.active ? " onair" : "")) +
        '"><td><span class="idx">' +
        String(index + 1).padStart(2, "0") +
        '</span><input type="checkbox" aria-label="选择节点 ' +
        (n.id + 1) +
        '" data-id="' +
        n.id +
        '" ' +
        (chosen ? "checked " : "") +
        (running ? "disabled" : "") +
        "></td>" +
        '<td><div class="node" title="' +
        esc(n.source ? n.source + " · " + name : name) +
        '"><b class="flag ' +
        code.toLowerCase() +
        '">' +
        esc(code) +
        "</b><span>" +
        esc(name) +
        "</span>" +
        (n.source ? '<small class="subSource">' + esc(n.source) + "</small>" : "") +
        (n.active
          ? "<small>当前</small>"
          : n.note
            ? '<small class="note">提示</small>'
            : '<small class="spareTag" data-spare="' +
              n.id +
              '" ' +
              (desk?.smart && desk?.warm?.slots?.some((s) => s.ms != null && s.id === n.id)
                ? ""
                : "hidden") +
              ">热备</small>") +
        "</div></td>" +
        '<td><span class="type ' +
        esc(n.kind) +
        '" title="' +
        esc(protocolName(n.kind)) +
        '">' +
        esc(n.kind === "WS" ? "WS + TLS" : n.kind) +
        "</span></td>" +
        '<td title="' +
        (r?.cold ? "首次 " + r.cold + " ms" : "") +
        '">' +
        delay +
        "</td><td>" +
        speed +
        "</td>" +
        '<td><span class="pill ' +
        cls +
        '"><i></i>' +
        esc(status) +
        "</span></td>" +
        '<td><button class="choose" data-use="' +
        n.id +
        '" ' +
        (n.note || n.active || busy || running ? "disabled" : "") +
        ">" +
        (n.active ? "当前" : n.note ? "提示" : "切换") +
        '</button><button class="single" title="只测此节点" aria-label="单测节点 ' +
        (n.id + 1) +
        '" data-one="' +
        n.id +
        '" ' +
        (n.note || running ? "disabled" : "") +
        ">" +
        ico("play") +
        "</button></td></tr>"
      );
    })
    .join("");
  $("empty").hidden = !!list.length;
  text(
    "empty",
    loading ? "正在读取当前分组…" : nodes.length ? "暂无匹配的节点" : "请添加订阅或刷新列表",
  );
}
$("go").onclick = () => {
  if (running) {
    post({ action: "stop" });
    $("go").disabled = true;
    return;
  }
  run();
};
$("load").onclick = load;
$("help").onclick = () => $("about").showModal();
$("dismiss").onclick = () => $("about").close();
$("modes").onclick = (e) => {
  const b = e.target.closest("[data-mode]");
  if (b && !running) {
    mode = b.dataset.mode;
    draw();
  }
};
$("body").onchange = (e) => {
  const el = e.target;
  if (el.dataset.id != null) {
    selected[el.checked ? "add" : "delete"](+el.dataset.id);
    draw();
  }
};
$("body").onclick = (e) => {
  const u = e.target.closest("[data-use]");
  if (u) {
    cmd({ action: "use", index: +u.dataset.use, key: currentKey });
    return;
  }
  const b = e.target.closest("[data-one]");
  if (b) {
    navigate("bench");
    run([+b.dataset.one]);
  }
};
$("pick").onchange = () => {
  filtered().forEach((n) => selected[$("pick").checked ? "add" : "delete"](n.id));
  draw();
};
$("clear").onclick = () => {
  selected.clear();
  draw();
};
$("query").oninput = $("filter").onchange = () => {
  document.querySelector(".scroll").scrollTop = 0;
  draw();
};
document.querySelectorAll("[data-sort]").forEach((th) => {
  th.tabIndex = 0;
  th.onclick = () => {
    const field = th.dataset.sort;
    asc = sortBy === field ? !asc : field !== "speed";
    sortBy = field;
    draw();
  };
  th.onkeydown = (e) => {
    if (e.key === "Enter") th.click();
  };
});
setInterval(() => {
  if (running) text("elapsed", "耗时 " + secs(performance.now() - began));
}, 100);
initDesk();
load();
