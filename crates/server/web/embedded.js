let activeTab = "asks";
let filterRepo = "";
let snap = null;
let queueItems = [];
let openTail = null;
let tailCache = {};

const esc = s => String(s ?? "").replace(/[&<>"]/g, c => ({ "&":"&amp;", "<":"&lt;", ">":"&gt;", "\"":"&quot;" }[c]));
const safeHttpUrl = raw => {
  try {
    return ["http:", "https:"].includes(new URL(raw).protocol) ? raw : "";
  } catch {
    return "";
  }
};
const link = (url, html) => {
  const safe = safeHttpUrl(url);
  return safe ? `<a href="${esc(safe)}" target="_blank" rel="noreferrer">${html}</a>` : html;
};
const relTime = ts => {
  if (!ts) return "";
  const d = Math.max(0, Math.floor(Date.now() / 1000) - ts);
  if (d < 60) return `${d}s ago`;
  if (d < 3600) return `${Math.floor(d / 60)}m ago`;
  if (d < 86400) return `${Math.floor(d / 3600)}h ago`;
  return `${Math.floor(d / 86400)}d ago`;
};

async function api(path, opts) {
  const r = await fetch(path, opts);
  const data = await r.json().catch(() => ({}));
  if (!r.ok) throw new Error(data.error || `HTTP ${r.status}`);
  return data;
}

async function refresh() {
  const [s, q] = await Promise.all([
    api("/api/v1/status"),
    api("/api/v1/queue?all=false")
  ]);
  snap = s;
  queueItems = q;
  renderHeader();
  renderBody();
}

function repoWeb(name) {
  const r = (snap?.repos || []).find(x => x.name === name);
  return r ? r.web_url : "";
}

function renderHeader() {
  const repos = snap?.repos || [];
  const sel = document.getElementById("repoFilter");
  const cur = sel.value;
  sel.innerHTML = `<option value="">All repos (${repos.length})</option>` +
    repos.map(r => `<option value="${esc(r.name)}">${esc(r.name)}</option>`).join("");
  sel.value = cur;

  document.getElementById("repos").innerHTML = repos.map(r => `
    <span class="repo-chip">
      ${link(r.web_url, `<strong>${esc(r.name)}</strong>`)}
      <span class="cap">${r.in_flight}/${r.effective_cap}${r.recovery_active ? ` auto_recovery ${(r.recovery_issues || []).map(n => `#${n}`).join(", ")}` : ""}</span>
      ${r.paused ? `<span class="badge warn">paused</span>` : ""}
      ${r.open_asks ? `<span class="badge accent">${r.open_asks} ask</span>` : ""}
    </span>
  `).join("");

  const asks = filtered(snap?.open_asks || []);
  const lanes = filtered(snap?.active_lanes || []);
  const queue = filtered(queueItems || []);
  const evs = filtered(snap?.recent_events || []);
  document.getElementById("cnt-asks").textContent = asks.length;
  document.getElementById("cnt-lanes").textContent = lanes.length;
  document.getElementById("cnt-queue").textContent = queue.length;
  document.getElementById("cnt-events").textContent = evs.length;
}

function filtered(arr) {
  if (!filterRepo) return arr;
  return arr.filter(x => x.repo === filterRepo);
}

function stageBadge(stage) {
  const cls = stage === "merged" ? "ok" : (stage === "parked" || stage === "fix" ? "err" : (stage === "queued" ? "" : "accent"));
  return `<span class="badge ${cls}">${esc(stage)}</span>`;
}

function renderBody() {
  const el = document.getElementById("view");
  if (!snap) { el.innerHTML = `<div class="empty">Loading...</div>`; return; }

  if (activeTab === "asks") {
    const asks = filtered(snap.open_asks || []);
    if (!asks.length) { el.innerHTML = `<div class="empty">No open asks. Everything is flowing.</div>`; return; }
    el.innerHTML = asks.map(a => {
      const base = repoWeb(a.repo);
      const issueLink = a.issue
        ? link(`${base}/issues/${a.issue}`, `#${a.issue}`)
        : `<span class="badge accent">fleet / repo-wide</span>`;
      const opts = (a.options || []).map(o =>
        `<button data-act="answer" data-id="${esc(a.id)}" data-choice="${esc(o)}">${esc(o)}</button>`
      ).join("");
      return `
        <div class="card">
          <div class="row">
            <div class="meta"><strong>${esc(a.repo)}</strong> ${issueLink} <span class="badge warn">${esc(a.kind)}</span> <span>${relTime(a.created_at)}</span></div>
            <span class="meta">${esc(a.id)}</span>
          </div>
          <div style="margin-top:8px;white-space:pre-wrap">${esc(a.question)}</div>
          <div class="opts">
            ${opts}
            <input placeholder="Custom answer..." style="flex:1;min-width:160px" />
            <button class="primary" data-act="reply" data-id="${esc(a.id)}">Reply</button>
          </div>
        </div>`;
    }).join("");
    return;
  }

  if (activeTab === "lanes") {
    const lanes = filtered(snap.active_lanes || []);
    if (!lanes.length) { el.innerHTML = `<div class="empty">No active shed lanes.</div>`; return; }
    el.innerHTML = lanes.map(l => `
      <div class="card">
        <div class="row">
          <div>
            <strong>${esc(l.name)}</strong>
            <span class="badge ${l.state === "running" || l.state === "working" || l.state === "idle" ? "ok" : "warn"}">${esc(l.state)}</span>
            ${l.role ? `<span class="badge accent">${esc(l.role)}</span>` : ""}
          </div>
          <div class="meta">
            ${l.repo ? `<span>${esc(l.repo)}${l.issue ? ` #${l.issue}` : ""}</span>` : ""}
            <button data-act="tail" data-lane="${esc(l.name)}">${openTail === l.name ? "Hide tail" : "View tail"}</button>
          </div>
        </div>
        ${openTail === l.name ? `<pre>${esc(tailCache[l.name] ?? "Loading...")}</pre>` : ""}
      </div>
    `).join("");
    return;
  }

  if (activeTab === "queue") {
    const items = filtered(queueItems || []);
    const repos = snap.repos || [];
    const form = repos.length ? `
      <div class="bar">
        <select id="qRepo">${repos.map(r => `<option value="${esc(r.name)}"${r.name === filterRepo ? " selected" : ""}>${esc(r.name)}</option>`).join("")}</select>
        <input id="qIssue" type="number" min="1" placeholder="Issue #" style="width:110px" />
        <button class="primary" data-act="enqueue">Enqueue issue</button>
      </div>` : "";
    if (!items.length) { el.innerHTML = form + `<div class="empty">Queue is empty.</div>`; return; }
    el.innerHTML = form + items.map(it => {
      const base = repoWeb(it.repo);
      const issueUrl = it.issue_url || `${base}/issues/${it.issue}`;
      const prLink = it.pr_number ? link(`${base}/pulls/${it.pr_number}`, `PR #${it.pr_number}`) : "";
      const blockers = (it.blocked_by || []).length ? `<span class="badge warn">blocked by ${it.blocked_by.map(b => `#${b}`).join(", ")}</span>` : "";
      const bundled = it.bundle?.is === "of" ? it.bundle.issues.map(b => `<div class="meta" style="margin:6px 0 0 14px">${link(`${base}/issues/${b.issue}`, `#${b.issue}`)} <span>${esc(b.title)}</span></div>`).join("") : "";
      return `
        <div class="card">
          <div class="row">
            <div>
              <strong>${esc(it.repo)}</strong>
              ${link(issueUrl, `#${it.issue}`)}
              ${it.title ? `<span>${esc(it.title)}</span>` : ""}
            </div>
            <div class="meta">
              ${stageBadge(it.stage)}
              ${prLink}
              ${blockers}
              ${it.round || it.workflow?.review_rounds ? `<span class="badge">r${it.round + (it.workflow?.review_rounds?.free || 0)}</span>` : ""}
              <button data-act="remove" data-repo="${esc(it.repo)}" data-issue="${esc(it.issue)}">Remove</button>
            </div>
          </div>
          ${it.waiting ? `<div class="meta" style="color:var(--err);margin-top:6px">${esc(it.waiting)}</div>` : ""}
          ${bundled}
        </div>`;
    }).join("");
    return;
  }

  const evs = filtered(snap.recent_events || []);
  if (!evs.length) { el.innerHTML = `<div class="empty">No events yet.</div>`; return; }
  el.innerHTML = evs.map(e => `
    <div class="card" style="padding:9px 13px">
      <div class="row">
        <div class="meta">
          <span class="badge accent">${esc(e.kind)}</span>
          <strong>${esc(e.repo)}</strong>
          ${e.issue ? `<span>#${e.issue}</span>` : ""}
          <span>by ${esc(e.actor)}</span>
        </div>
        <span class="meta">${relTime(e.ts)}</span>
      </div>
      ${e.data && Object.keys(e.data).length ? `<div class="meta" style="margin-top:4px;font-family:ui-monospace,monospace">${esc(JSON.stringify(e.data))}</div>` : ""}
    </div>
  `).join("");
}

const answerAsk = async (id, choice) => {
  await api(`/api/v1/asks/${encodeURIComponent(id)}/answer`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ choice, actor: "owner-ui" })
  });
  await refresh();
};

const reply = async (id, input) => {
  const v = input?.value?.trim();
  if (v) await answerAsk(id, v);
};

const toggleTail = async name => {
  if (openTail === name) { openTail = null; renderBody(); return; }
  openTail = name;
  renderBody();
  try {
    const res = await api(`/api/v1/lanes/${encodeURIComponent(name)}/tail?lines=120`);
    tailCache[name] = res.tail || "(empty)";
  } catch (e) {
    tailCache[name] = `Error: ${e.message}`;
  }
  renderBody();
};

const enqueueIssue = async () => {
  const repo = document.getElementById("qRepo").value;
  const issue = Number(document.getElementById("qIssue").value);
  if (!repo || !issue) return;
  await api("/api/v1/queue", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ repo, issue, actor: "owner-ui" })
  });
  await refresh();
};

const removeQueue = async (repo, issue) => {
  await api(`/api/v1/queue/${encodeURIComponent(repo)}/${issue}`, { method: "DELETE" });
  await refresh();
};

const actions = {
  answer: b => answerAsk(b.dataset.id, b.dataset.choice),
  reply: b => reply(b.dataset.id, b.parentElement.querySelector("input")),
  tail: b => toggleTail(b.dataset.lane),
  enqueue: () => enqueueIssue(),
  remove: b => removeQueue(b.dataset.repo, b.dataset.issue)
};

document.getElementById("view").addEventListener("click", e => {
  const btn = e.target.closest("button[data-act]");
  if (btn) actions[btn.dataset.act]?.(btn);
});

document.querySelectorAll(".tab").forEach(btn => {
  btn.addEventListener("click", () => {
    document.querySelectorAll(".tab").forEach(b => b.classList.remove("active"));
    btn.classList.add("active");
    activeTab = btn.dataset.tab;
    renderBody();
  });
});

document.getElementById("repoFilter").addEventListener("change", e => {
  filterRepo = e.target.value;
  renderHeader();
  renderBody();
});

document.getElementById("driveBtn").addEventListener("click", async () => {
  const btn = document.getElementById("driveBtn");
  btn.disabled = true;
  try {
    await api("/api/v1/drive", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ repo: filterRepo || null })
    });
    await refresh();
  } finally {
    btn.disabled = false;
  }
});

function connectSse() {
  const dot = document.getElementById("dot");
  const es = new EventSource("/api/v1/stream");
  es.onopen = () => dot.classList.add("live");
  es.addEventListener("update", () => refresh().catch(() => {}));
  es.onerror = () => {
    dot.classList.remove("live");
    es.close();
    setTimeout(connectSse, 4000);
  };
}

refresh().catch(() => {});
connectSse();
setInterval(() => refresh().catch(() => {}), 15000);
