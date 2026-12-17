"use strict";
let desk = null,
  currentKey = "",
  busy = false,
  editPlan = null,
  planIndex = 0,
  toastTimer,
  submitEditor;
let series = [],
  seq = -1,
  pendingEdit = false,
  changing = "";
let lastActivity = "";
let subDraft = null;
const enabledSubs = () => desk.enabled || [desk.group];
const selectable = (group) => (group.usable ?? group.count) > 0;
const page = () => document.body.dataset.page;
const formatBytes = (n) => {
  let i = 0;
  while (n >= 1024 && i < 3) {
    n /= 1024;
    i++;
  }
  return [n.toFixed(!i ? 0 : n >= 100 ? 0 : n >= 10 ? 1 : 2), ["B", "KiB", "MiB", "GiB"][i]];
};
function pretty(n) {
  return formatBytes(n).join(" ");
}
function toast(msg, bad = false, keep = false) {
  clearTimeout(toastTimer);
  const el = $("toast");
  el.hidden = !msg;
  el.classList.toggle("bad", bad);
  el.textContent = msg;
  if (!keep) toastTimer = setTimeout(() => (el.hidden = true), bad ? 7200 : 3200);
}
function navigate(to) {
  if (!desk && to !== "home") return;
  document.body.dataset.page = to;
  document
    .querySelectorAll("nav button")
    .forEach((b) => b.classList.toggle("active", b.dataset.page === to));
  if (to === "home") {
    selected.clear();
    draw();
    graph();
  }
  if (to === "bench") draw();
  if (to === "routes" && !editPlan) showPlan(desk.plan);
}
function deskBusy(state) {
  busy = state;
  document
    .querySelectorAll(
      "#switches button,#switches select,#stallLimit,#probe,#subscriptions button,#routes button.primary,#settings button,#coreVia,#load,.choose,#go",
    )
    .forEach((b) => (b.disabled = state || !desk));
  if (!state && !desk) $("load").disabled = false;
  if (state) document.querySelectorAll("#subscriptions input").forEach((c) => (c.disabled = true));
  if (!state && desk) {
    $("port").disabled = $("savePort").disabled = $("bypass").disabled = desk.system;
    draw();
    showSubs();
    ruleControls();
  }
}
function cmd(v) {
  if (busy || !desk || loading) {
    return;
  }
  if (running && !["auto", "smart", "codex", "stall", "system", "check", "tray"].includes(v.action)) {
    toast("请先停止正在运行的测速");
    return;
  }
  changing = v.action;
  deskBusy(true);
  toast(
    {
      system: "正在切换系统代理…",
      use: "正在验证目标节点…",
      groups: "正在应用订阅选择…",
      group: "正在验证分组，首选节点不可用时会检查同组备选…",
      updateSub: "正在下载并验证订阅…",
      updateCores: "正在检查内核，更新完成前将继续使用当前线路…",
      addSub: "正在添加订阅…",
      check: "正在检查线路…",
    }[v.action] || "正在应用…",
    false,
    true,
  );
  post(v);
}
let coreProgress = { xray: 0, sing: 0 };
function setupState(stage, message) {
  document.body.dataset.page = "setup";
  const ready = ["ready", "inputError"].includes(stage);
  $("firstSubmit").disabled = $("firstImport").disabled = !ready;
  $("retryOptions").hidden = stage !== "failed";
  $("setupProgress").hidden = ready || stage === "failed";
  if (stage === "install" || stage === "busy") {
    coreProgress = { xray: 0, sing: 0 };
    $("setupProgress").removeAttribute("value");
  }
  text("setupMessage", stage === "ready" ? "内核已就绪 · " + message : message);
  $("setupMessage").classList.toggle("bad", ["failed", "inputError"].includes(stage));
}
function coreStatus(v) {
  const installing = page() === "setup";
  let msg = v.message;
  if (["xray", "sing"].includes(v.part)) {
    coreProgress[v.part] = v.percent;
    msg = "正在下载　Xray " + coreProgress.xray + "%　·　sing-box " + coreProgress.sing + "%";
    if (installing) $("setupProgress").value = coreProgress.xray + coreProgress.sing;
  }
  const el = installing ? "setupMessage" : "coreMessage";
  $(el).classList.toggle("bad", !!v.bad);
  text(el, msg);
}
function deskEvent(v) {
  switch (v.type) {
    case "setup":
      setupState(v.stage, v.message);
      return true;
    case "cores":
      coreStatus(v);
      return true;
    case "traffic":
      if (v.epoch !== seq) return true;
      if (series.length >= 60) series.shift();
      series.push([v.down, v.up]);
      setRates(v);
      if (page() === "home") graph();
      return true;
    case "gap":
      if (v.epoch === seq) {
        text("chartTitle", "读取计数失败");
        text("down", "—");
        text("up", "—");
      }
      return true;
    case "warm":
      if (desk && v.epoch === seq && desk.smart) {
        desk.warm = v.warm;
        if (v.guard) desk.guard = v.guard;
        showWarm();
      }
      return true;
    case "health":
      stateHealth(v);
      return true;
    case "idle":
      if (changing === "check") toast("");
      changing = "";
      deskBusy(false);
      return true;
    case "notice":
      if (changing === "updateCores") coreStatus(v);
      toast(v.message, v.bad);
      lastActivity = new Date().toLocaleTimeString("zh-CN", { hour12: false }) + "  " + v.message;
      text("activity", lastActivity);
      $("activity").title = lastActivity;
      if (pendingEdit) {
        pendingEdit = false;
        if (!v.bad) $("editor").close();
        else {
          text("editorError", v.message);
          $("editorError").hidden = false;
        }
        $("saveEdit").disabled = false;
      }
      return true;
    default:
      return false;
  }
}
function showWarm() {
  const on = !!(desk.smart && desk.auto);
  $("smartSwitch").setAttribute("aria-checked", String(on));
  $("hotStrip").hidden = !on;
  const guarding = !!(on && desk.codex);
  $("codexSwitch").setAttribute("aria-checked", String(guarding));
  $("guardRow").hidden = !guarding;
  const guard = desk.guard || {};
  const labels = {
    checking: "验证中",
    ok: "WebSocket 已验证",
    failed: "连接失败 · 等待热备",
    recheck: "正在复核",
    missing: "未找到 Codex CLI",
    uncertain: "无法确认 · 请检查登录或限流",
  };
  text(
    "guardState",
    "Codex · " + (guard.stalled ? "发送阻塞，复核热备" : labels[guard.state] || labels.checking),
  );
  $("guardState").classList.toggle("issue", guard.stalled || guard.state !== "ok");
  text(
    "guardPath",
    guard.connected ? "已检测到 Codex 连接" : "尚未检测到 Codex 连接 · 本地端口 " + desk.actual,
  );
  $("guardPath").title = "只有实际经过 127.0.0.1:" + desk.actual + " 的 Codex 连接才会受到保护";
  text("editStall", (desk.stall === 0 ? "静默判断已关闭" : "静默 " + (desk.stall || 10) + " 秒") + "  ›");
  $("stallLimit").value = String(desk.stall ?? 10);
  const slots = on ? desk.warm?.slots || [] : [];
  const count = slots.filter((s) => s.ms != null).length;
  const checking = desk.warm?.checking;
  const times = desk.warm?.readyMs || [];
  const elapsed = (i) => times[i] == null ? "等待中" : (times[i] / 1000).toFixed(2) + " 秒";
  const summary = "本轮首次就绪 · 第 1 个 " + elapsed(0) + " · 第 2 个 " + elapsed(1);
  $("warmProgress").hidden = !on;
  text("warmTiming", summary);
  $("hotCount").title = summary;
  text("reserveCount", "热备 " + count + "/2 · 初筛候选 " + (desk.warm?.reserve || 0) + " 个");
  $("reserveCount").title = guarding
    ? "初筛通过后还需验证 Codex HTTP 和 WebSocket，验证通过才计入热备。"
    : "初筛通过后还需验证独立代理连接。";
  $("hotStrip").classList.toggle("degraded", count < 2 || !!checking);
  text("hotCount", checking ? "复核线路" : count + " / 2 就绪");
  for (let i = 0; i < 2; i++) {
    const el = $("reserve" + i);
    const slot = slots[i],
      n = nodes[slot?.id];
    const ready = slot?.ms != null;
    el.classList.toggle("ready", ready);
    el.title = n
      ? (n.source ? n.source + " · " : "") + n.name + (guarding && slot.codex ? " · Codex HTTP 和 WebSocket 已验证" : "")
      : "没有其他可用节点时会定时重试";
    const name = n ? parts(n)[1].split(/\s*[|｜]\s*/)[0] : "等待可用节点";
    el.innerHTML =
      "<i></i><span>热备 " +
      (i + 1) +
      "</span><b>" +
      esc(name) +
      "</b><strong>" +
      (ready ? (guarding && slot.codex ? "✓ " : "") + slot.ms + " ms" : n ? "验证中" : desk.warm?.screening ? "初筛中" : "待补位") +
      "</strong>";
  }
  document.querySelectorAll("[data-spare]").forEach((el) => {
    el.hidden = !slots.some((s) => s.ms != null && s.id === Number(el.dataset.spare));
  });
}
function stateHealth(v) {
  const failed = v.latency == null && v.failures;
  text("lag", v.latency ? v.latency + " ms" : failed ? "重测" : "检测中");
  text(
    "linkState",
    v.search
      ? desk?.smart
        ? "等待可用热备"
        : "寻找备选"
      : failed && desk?.smart
        ? "正在复核"
        : failed
          ? "探测失败 " + v.failures + " 次"
          : v.latency
            ? "节点可用"
            : "本地就绪",
  );
  $("linkState").classList.toggle("warning", !!failed);
}
function setRates(v) {
  for (const k of ["down", "up"]) {
    const [x, unit] = formatBytes(v[k]);
    text(k, x);
    text(k + "Unit", unit + "/s");
  }
  text("rx", pretty(v.received));
  text("tx", pretty(v.sent));
  text("chartTitle", "最近 60 秒");
  const t = v.seconds;
  text(
    "duration",
    [Math.floor(t / 3600), Math.floor((t % 3600) / 60), t % 60]
      .map((n) => String(n).padStart(2, "0"))
      .join(":"),
  );
}
function graph() {
  const c = $("graph");
  const w = c.clientWidth,
    h = c.clientHeight;
  if (!w || !h) return;
  const r = window.devicePixelRatio || 1;
  c.width = w * r;
  c.height = h * r;
  const g = c.getContext("2d");
  g.scale(r, r);
  const x0 = 0,
    x1 = w - 5,
    y0 = 8,
    y1 = h - 19;
  const high = Math.max(1024, ...series.flat()) * 1.12;
  g.font = '11px "Segoe UI"';
  g.textBaseline = "middle";
  g.fillStyle = "#a9c1d0";
  for (let i = 0; i <= 3; i++) {
    const y = y0 + ((y1 - y0) * i) / 3;
    g.strokeStyle = "#bfd8e422";
    g.beginPath();
    g.moveTo(0, y);
    g.lineTo(x1, y);
    g.stroke();
  }
  g.fillText(pretty(high) + "/s", 1, 6);
  ["60 秒前", "45 秒", "30 秒", "15 秒", "现在"].forEach((s, i) => {
    g.textAlign = i === 0 ? "left" : i === 4 ? "right" : "center";
    g.fillText(s, (i * x1) / 4, h - 6);
  });
  ["#52e4c3", "#77b2ff"].forEach((color, k) => {
    if (!series.length) return;
    const path = new Path2D(),
      xs = (i) => x0 + ((60 - series.length + i) * (x1 - x0)) / 59,
      ys = (p) => y1 - ((y1 - y0) * p[k]) / high;
    series.forEach((p, i) => {
      if (i === 0) path.moveTo(xs(i), ys(p));
      else path.lineTo(xs(i), ys(p));
    });
    let shape = new Path2D(path);
    shape.lineTo(x1, y1);
    shape.lineTo(xs(0), y1);
    shape.closePath();
    const grad = g.createLinearGradient(0, y0, 0, y1);
    grad.addColorStop(0, color + "46");
    grad.addColorStop(1, color + "03");
    g.fillStyle = grad;
    g.fill(shape);
    g.lineWidth = 1.8;
    g.strokeStyle = color;
    g.lineJoin = "round";
    g.stroke(path);
    g.fillStyle = color;
    g.beginPath();
    g.arc(x1, ys(series.at(-1)), 2.6, 0, Math.PI * 2);
    g.fill();
  });
}
function syncDesk(v) {
  const old = desk;
  desk = v.desk;
  text("coreVersions", desk.cores || "本地内核");
  if (!old || old.groups.length !== desk.groups.length ||
      String(old.enabled) !== String(desk.enabled) || changing === "reimport") subDraft = null;
  let offset = 0;
  for (const index of enabledSubs()) {
    const group = desk.groups[index];
    for (let j = 0; j < group.count && offset < nodes.length; j++) {
      nodes[offset++].source = enabledSubs().length > 1 ? group.name : "";
    }
  }
  currentKey = v.key;
  if (seq !== desk.epoch) {
    seq = desk.epoch;
    series = [];
    setRates({ up: 0, down: 0, sent: 0, received: 0, seconds: 0 });
    graph();
  }
  const n = nodes[desk.selected];
  if (!n) return;
  text("current", parts(n)[1].split(/\s*[|｜]\s*/)[0]);
  $("current").title = n.name;
  text("coreLabel", protocolName(n.kind));
  text("groupLabel", desk.groups[desk.group].name +
    (enabledSubs().length > 1 ? " · 已启用 " + enabledSubs().length + " 个订阅" : ""));
  $("groupLabel").title = enabledSubs().map((i) => desk.groups[i].name).join(" · ");
  stateHealth(desk);
  $("source").innerHTML = "<i></i>127.0.0.1:" + desk.actual;
  $("source").title = "本机 HTTP / SOCKS5 端口";
  $("source").style.cursor = "pointer";
  $("sys").setAttribute("aria-checked", String(desk.system));
  $("failover").setAttribute("aria-checked", String(desk.auto));
  showWarm();
  text("ownership", desk.system ? "Windows 已接管" : "仅本地监听 · 未接管 Windows");
  $("sys").title = desk.system
    ? "关闭后恢复接管前的系统代理"
    : "开启后，遵循 Windows 系统代理的应用将使用 PulseDesk";
  $("quickPlan").innerHTML = desk.plans
    .map((p, i) => '<option value="' + i + '">' + esc(p.name) + "</option>")
    .join("");
  $("quickPlan").value = desk.plan;
  if (!old || changing === "port" || changing === "reimport") {
    $("port").value = desk.port;
    $("bypass").value = desk.bypass;
  }
  if (!old || changing === "dns" || changing === "reimport")
    $("dns").value = JSON.stringify(desk.dns, null, 2);
  text(
    "portNote",
    "当前端口 " +
      desk.actual +
      (desk.port !== desk.actual ? "，首选端口 " + desk.port + " 启动时被占用。" : "。"),
  );
  if (!old || ["plan", "savePlan", "deletePlan", "reimport"].includes(changing)) showPlan(desk.plan);
  showSubs();
  deskBusy(false);
}
function openForm(title, html, save, accept = "保存") {
  text("editorTitle", title);
  $("editorFields").innerHTML = html;
  $("editorError").hidden = true;
  text("saveEdit", accept);
  $("saveEdit").disabled = false;
  submitEditor = save;
  $("editor").showModal();
}
function confirmAction(title, explain, action) {
  openForm(title, "<p>" + esc(explain) + "</p>", () => cmd(action), "确认");
}
function updateSubSelection() {
  const boxes = [...document.querySelectorAll("[data-enable-sub]")];
  const checked = boxes.filter((box) => box.checked).map((box) => +box.dataset.enableSub);
  const count = desk.groups.filter(selectable).length;
  const total = checked.reduce((sum, i) => sum + (desk.groups[i].usable ?? desk.groups[i].count), 0);
  const changed = String(checked) !== String(enabledSubs());
  subDraft = changed ? checked : null;
  $("allSubs").checked = count > 0 && checked.length === count;
  $("allSubs").indeterminate = checked.length > 0 && checked.length < count;
  $("allSubs").disabled = busy || !count;
  $("resetSubs").hidden = !changed;
  $("applySubs").disabled = busy || !changed || !checked.length;
  text("subSummary", checked.length
    ? (changed ? "已选 " : "已启用 ") + checked.length + " / " + desk.groups.length + " 个订阅 · " + total + " 个节点"
    : "请至少选择一个订阅");
}
function showSubs() {
  if (!desk) return;
  $("subCards").innerHTML = desk.groups
    .map((s, i) => {
      const active = enabledSubs().includes(i);
      const chosen = (subDraft || enabledSubs()).includes(i) && selectable(s);
      return (
        '<div class="card"><input type="checkbox" id="subPick' + i + '" data-enable-sub="' + i + '" ' +
        (chosen ? "checked " : "") + (busy || !selectable(s) ? "disabled " : "") + '/>' +
        '<label class="mark" aria-hidden="true" for="subPick' + i + '">' + ico("layers") +
        '</label><div class="subDetails"><h3><label for="subPick' + i + '">' +
        esc(s.name) + "</label>" +
        (i === desk.group ? "<small>主节点来源</small>" : active ? "<small>已启用</small>" : "") +
        "</h3><p>" +
        s.count +
        " 条记录 · " +
        (s.updated ? new Date(s.updated * 1000).toLocaleString("zh-CN") : "本地导入") +
        (s.interval ? " · 每 " + s.interval + " 小时更新" : " · 手动更新") +
        (s.notice
          ? '<span class="subNotice">' + esc(s.notice) + "</span>"
          : s.skipped ? " · 跳过 " + s.skipped + " 条" : "") +
        "</p></div>" +
        (selectable(s) && (!active || enabledSubs().length > 1)
          ? '<button class="lineBtn" data-sub="group" data-index="' + i + '">单独使用</button>' : "") +
        (s.canUpdate
          ? '<button class="lineBtn" data-sub="updateSub" data-index="' + i + '">立即更新</button>'
          : "") +
        '<button class="lineBtn" data-sub="editSub" data-index="' +
        i +
        '">编辑</button><button class="lineBtn danger" data-sub="deleteSub" data-index="' +
        i +
        '" ' +
        (active ? 'disabled title="请先取消勾选并应用"' : "") +
        ">移除</button></div>"
      );
    })
    .join("");
  updateSubSelection();
}
function editSub(i) {
  const g = desk.groups[i];
  const add = !g;
  openForm(
    add ? "添加订阅" : "编辑订阅",
    '<label>订阅名称<input required id="subName" maxlength="56" value="' +
      esc(g?.name || "") +
      '"></label><label>HTTPS 订阅链接<input type="password" autocomplete="off" spellcheck="false" id="subURL" ' +
      (add ? 'required placeholder="https://…"' : 'placeholder="留空保留原链接"') +
      '></label><label>更新周期<select id="interval">' +
      [0, 1, 6, 12, 24, 48]
        .map(
          (h) =>
            '<option value="' +
            h +
            '" ' +
            (h === g?.interval ? "selected" : "") +
            ">" +
            (h ? "每 " + h + " 小时" : "仅手动更新") +
            "</option>",
        )
        .join("") +
      "</select></label><p>支持 Base64 或逐行 VLESS、Trojan、Shadowsocks、VMess 和 Hysteria2 分享链接。订阅导入保留 TLS 证书校验。定时更新通过当前节点进行。链接只保存在 Windows 当前用户的加密配置中。</p>",
    () => {
      const v = {
        action: add ? "addSub" : "editSub",
        index: i,
        name: $("subName").value,
        url: $("subURL").value,
        interval: +$("interval").value,
        direct: $("downloadVia").value === "direct",
      };
      if (busy || running) throw Error("请等待当前任务结束");
      pendingEdit = true;
      $("saveEdit").disabled = true;
      cmd(v);
      return false;
    },
  );
}
const routeNames = { proxy: "代理", direct: "直连", block: "拦截" };
function ruleControls() {
  if (!desk) return;
  $("removePlan").disabled = planIndex === desk.plan || planIndex >= desk.plans.length || busy;
}
function showPlan(i) {
  planIndex = i;
  editPlan = structuredClone(desk.plans[i] || desk.plans[desk.plan]);
  if (i === desk.plans.length) editPlan.name += " 副本";
  $("planList").innerHTML =
    desk.plans
      .map(
        (p, j) =>
          '<option value="' + j + '">' + esc(p.name) + (desk.plan === j ? " · 使用中" : "") + "</option>",
      )
      .join("") + (i === desk.plans.length ? '<option value="' + i + '">新方案</option>' : "");
  $("planList").value = i;
  $("planName").value = editPlan.name;
  $("strategy").value = editPlan.strategy;
  showRules();
  ruleControls();
}
function showRules() {
  $("rulesList").innerHTML = editPlan.rules
    .map((r, i) => {
      const desc = [...(r.Domain || []), ...(r.Ip || []), ...(r.Protocol || []), r.Network, r.Port]
        .filter(Boolean)
        .join(" · ");
      return (
        '<div class="rule ' +
        (r.Enabled === false ? "off" : "") +
        '" data-n="' +
        i +
        '"><span class="index">' +
        (i + 1) +
        '</span><input type="checkbox" aria-label="启用规则 ' +
        (i + 1) +
        '" ' +
        (r.Enabled !== false ? "checked" : "") +
        "><div><strong>" +
        esc(r.Remarks || "未命名规则") +
        '</strong><p title="' +
        esc(desc) +
        '">' +
        esc(desc) +
        '</p></div><span class="route ' +
        esc(r.OutboundTag) +
        '">' +
        esc(routeNames[r.OutboundTag] || r.OutboundTag) +
        '</span><button class="icon" data-move="-1" title="上移" ' +
        (i === 0 ? "disabled" : "") +
        '>↑</button><button class="icon" data-move="1" title="下移" ' +
        (i === editPlan.rules.length - 1 ? "disabled" : "") +
        '>↓</button><button class="lineBtn" data-edit>编辑</button><button class="danger" data-del>移除</button></div>'
      );
    })
    .join("");
}
function editRule(i) {
  const r = editPlan.rules[i] || { Enabled: true, OutboundTag: "proxy" };
  const opts = (items, cur) =>
    Object.entries(items)
      .map(([v, k]) => '<option value="' + v + '" ' + (v === cur ? "selected" : "") + ">" + k + "</option>")
      .join("");
  openForm(
    i === editPlan.rules.length ? "添加规则" : "编辑规则",
    '<div class="pair"><label>名称<input required id="rName" value="' +
      esc(r.Remarks || "") +
      '"></label><label>出口<select id="rOut">' +
      opts(routeNames, r.OutboundTag) +
      '</select></label></div><label>域名，每行一项<textarea id="rDomain" rows="3" placeholder="domain:example.com">' +
      esc((r.Domain || []).join("\n")) +
      '</textarea></label><label>IP 或网段，每行一项<textarea id="rIp" rows="2" placeholder="192.0.2.0/24">' +
      esc((r.Ip || []).join("\n")) +
      '</textarea></label><div class="pair"><label>网络<select id="rNet">' +
      opts({ "": "全部", tcp: "TCP", udp: "UDP", "tcp,udp": "TCP + UDP" }, r.Network) +
      '</select></label><label>端口<input id="rPort" placeholder="443 或 80,443" value="' +
      esc(r.Port || "") +
      '"></label><label>协议<input id="rProto" value="' +
      esc((r.Protocol || []).join(",")) +
      '"></label></div><p>同一规则中的不同条件需要同时匹配。添加后可用箭头调整顺序，最后点击保存并应用。</p>',
    () => {
      const read = (id) => $(id).value.trim(),
        lines = (id) =>
          read(id)
            .split(/\n/)
            .map((s) => s.trim())
            .filter(Boolean);
      const next = {
        ...r,
        Remarks: read("rName"),
        OutboundTag: read("rOut"),
        Domain: lines("rDomain"),
        Ip: lines("rIp"),
        Port: read("rPort"),
        Network: read("rNet"),
        Protocol: read("rProto")
          .split(",")
          .map((s) => s.trim())
          .filter(Boolean),
      };
      if (!next.Domain.length && !next.Ip.length && !next.Port && !next.Network && !next.Protocol.length)
        throw Error("请设置至少一个匹配条件");
      editPlan.rules[i] = next;
      showRules();
    },
    "加入方案",
  );
}
function initDesk() {
  $("retrySetup").onclick = () => {
    setupState("install", "正在重试…");
    post({ action: "retrySetup", direct: $("retryDirect").checked });
  };
  $("firstForm").onsubmit = (e) => {
    e.preventDefault();
    if ($("firstSubmit").disabled) return;
    setupState("busy", "正在获取订阅…");
    post({ action: "firstSub", name: $("firstName").value.trim(), url: $("firstURL").value.trim(),
      direct: $("firstDirect").checked, system: $("firstSystem").checked });
  };
  $("firstImport").onclick = () => {
    setupState("busy", "正在导入配置…");
    post({ action: "firstImport", path: $("firstPath").value.trim(), system: $("firstSystem").checked });
  };
  $("updateCores").onclick = () => {
    coreProgress = { xray: 0, sing: 0 };
    cmd({ action: "updateCores", via: $("coreVia").value, direct: $("coreVia").value === "direct" });
  };
  $("source").onclick = () => navigate("settings");
  $("nav").onclick = (e) => {
    const b = e.target.closest("button");
    if (b) navigate(b.dataset.page);
  };
  $("tray").onclick = () => post({ action: "tray" });
  $("fast").onclick = () => {
    navigate("bench");
    mode = "smart";
    draw();
  };
  $("probe").onclick = () => cmd({ action: "check" });
  $("sys").onclick = () => cmd({ action: "system", value: !desk.system });
  $("smartSwitch").onclick = () => cmd({ action: "smart", value: !desk.smart });
  $("codexSwitch").onclick = () => cmd({ action: "codex", value: !desk.codex });
  $("editStall").onclick = () => {
    navigate("settings");
    $("guardHelp").scrollIntoView({ block: "center" });
    $("stallLimit").focus();
  };
  $("stallLimit").onchange = () => cmd({ action: "stall", value: +$("stallLimit").value });
  $("failover").onclick = () => cmd({ action: "auto", value: !desk.auto });
  $("quickPlan").onchange = () => {
    const index = +$("quickPlan").value;
    $("quickPlan").value = desk.plan;
    cmd({ action: "plan", index });
  };
  $("allSubs").onchange = (e) => {
    document.querySelectorAll("[data-enable-sub]").forEach((c) => {
      if (!c.disabled) c.checked = e.target.checked;
    });
    updateSubSelection();
  };
  $("subCards").onchange = updateSubSelection;
  $("resetSubs").onclick = () => {
    subDraft = null;
    showSubs();
  };
  $("applySubs").onclick = () => {
    if (subDraft?.length) cmd({ action: "groups", indices: [...subDraft] });
  };
  $("addGroup").onclick = () => editSub(desk.groups.length);
  $("subCards").onclick = (e) => {
    const b = e.target.closest("[data-sub]");
    if (!b) return;
    const action = b.dataset.sub,
      index = +b.dataset.index;
    if (action === "editSub") editSub(index);
    else if (action === "deleteSub")
      confirmAction("移除订阅", "将移除本地订阅及其节点，原 v2rayN 配置不受影响。", { action, index });
    else cmd({ action, index, direct: $("downloadVia").value === "direct" });
  };
  $("reimport").onclick = () =>
    openForm("导入 v2rayN 配置",
      '<p>将覆盖本地订阅、节点、分流和 DNS，包括后来新增的订阅。原配置文件不会被修改。</p>' +
      '<label>v2rayN 或 guiConfigs 目录<input id="importPath" placeholder="留空使用上次目录或自动查找" spellcheck="false" /></label>',
      () => cmd({ action: "reimport", path: $("importPath").value.trim() }), "确认覆盖");
  $("editorForm").onsubmit = (e) => {
    e.preventDefault();
    try {
      if (submitEditor() !== false) $("editor").close();
    } catch (ex) {
      text("editorError", ex.message);
      $("editorError").hidden = false;
    }
  };
  $("editor").onclose = () => {
    $("editorFields").replaceChildren();
    submitEditor = null;
  };
  $("back").onclick = $("cancelEditor").onclick = () => $("editor").close();
  $("planList").onchange = () => showPlan(+$("planList").value);
  $("clonePlan").onclick = () => {
    const from = structuredClone(editPlan);
    showPlan(desk.plans.length);
    editPlan = from;
    $("planName").value = from.name + " 副本";
    $("strategy").value = from.strategy;
    showRules();
  };
  $("removePlan").onclick = () =>
    confirmAction("删除方案", "该操作只会移除 PulseDesk 中的分流方案。", {
      action: "deletePlan",
      index: planIndex,
    });
  $("newRule").onclick = () => editRule(editPlan.rules.length);
  $("rulesList").onchange = (e) => {
    if (e.target.matches("input"))
      editPlan.rules[+e.target.closest(".rule").dataset.n].Enabled = e.target.checked;
  };
  $("rulesList").onclick = (e) => {
    const b = e.target.closest("button");
    if (!b) return;
    const i = +b.closest(".rule").dataset.n;
    const r = editPlan.rules;
    if (b.hasAttribute("data-edit")) {
      editRule(i);
      return;
    }
    if (b.hasAttribute("data-del")) r.splice(i, 1);
    if (b.dataset.move) {
      const j = i + +b.dataset.move;
      [r[i], r[j]] = [r[j], r[i]];
    }
    showRules();
  };
  $("applyPlan").onclick = () => {
    editPlan.name = $("planName").value.trim();
    editPlan.strategy = $("strategy").value;
    cmd({ action: "savePlan", index: planIndex, data: editPlan });
  };
  $("savePort").onclick = () => cmd({ action: "port", port: +$("port").value, bypass: $("bypass").value });
  $("saveDns").onclick = () => {
    try {
      cmd({ action: "dns", data: JSON.parse($("dns").value) });
    } catch {
      toast("请检查 DNS 的 JSON 格式", true);
    }
  };
  window.addEventListener("resize", graph);
  $("sample").insertAdjacentHTML("afterend", '<span id="activity"></span>');
  navigate("home");
  deskBusy(true);
}
