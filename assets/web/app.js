const $ = (sel) => document.querySelector(sel);

async function api(path, opts = {}) {
  const r = await fetch(path, {
    headers: { "Content-Type": "application/json", ...opts.headers },
    ...opts,
  });
  if (!r.ok) {
    const t = await r.text();
    throw new Error(t || r.statusText);
  }
  return r.json().catch(() => ({}));
}

function formatBytes(n) {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / (1024 * 1024)).toFixed(1)} MB`;
}

function cookieFreshness(s) {
  if (!s.cookies_present) return { cls: "bad", text: "not found" };
  let label = s.cookies_path;
  if (s.cookies_age_seconds != null) {
    label += ` (updated ${Math.floor(s.cookies_age_seconds / 60)} min ago)`;
  }
  return { cls: s.cookies_stale ? "bad" : "ok", text: label };
}

async function loadStatus() {
  const s = await api("/api/status");
  const grid = $("#status-grid");
  const cookies = cookieFreshness(s);
  grid.innerHTML = `
    <div><dt>Scrape binary</dt><dd>${s.scrape_bin}</dd></div>
    <div><dt>Output dir</dt><dd>${s.output_dir}</dd></div>
    <div><dt>Lightpanda</dt><dd class="${s.lightpanda_configured ? "ok" : "bad"}">${s.lightpanda_configured ? "configured" : "missing"}</dd></div>
    <div><dt>Cookies</dt><dd class="${cookies.cls}">${cookies.text}</dd></div>
  `;
  renderStatusWarnings(s.warnings || []);
}

function renderStatusWarnings(warnings) {
  let banner = $("#status-warnings");
  if (!banner) {
    banner = document.createElement("div");
    banner.id = "status-warnings";
    banner.className = "warnings";
    const grid = $("#status-grid");
    grid.parentNode.insertBefore(banner, grid.nextSibling);
  }
  banner.replaceChildren();
  banner.classList.toggle("hidden", warnings.length === 0);
  for (const w of warnings) {
    const line = document.createElement("p");
    line.className = "warning";
    line.textContent = w;
    banner.appendChild(line);
  }
}

function syncFormMode() {
  const kind = $("#kind").value;
  $("#url-fields").classList.toggle("hidden", kind === "http_only");
  $("#query-fields").classList.toggle("hidden", kind !== "full");
  $("#artifact-field").classList.toggle("hidden", kind !== "http_only");
}

document.querySelectorAll(".tab").forEach((btn) => {
  btn.addEventListener("click", () => {
    document.querySelectorAll(".tab").forEach((b) => b.classList.remove("active"));
    document.querySelectorAll(".panel").forEach((p) => p.classList.remove("active"));
    btn.classList.add("active");
    $(`#tab-${btn.dataset.tab}`).classList.add("active");
    if (btn.dataset.tab === "jobs") loadJobs();
    if (btn.dataset.tab === "artifacts") loadArtifacts();
  });
});

$("#kind").addEventListener("change", syncFormMode);

function appendLog(text) {
  const el = $("#live-log");
  el.textContent += text;
  el.scrollTop = el.scrollHeight;
}

function streamJob(jobId) {
  const el = $("#live-log");
  el.textContent = "";
  const es = new EventSource(`/api/jobs/${jobId}/stream`);
  es.onmessage = (ev) => {
    if (ev.data.includes("[done]")) {
      es.close();
      return;
    }
    appendLog(ev.data);
  };
  es.onerror = () => es.close();
}

$("#run-form").addEventListener("submit", async (e) => {
  e.preventDefault();
  const kind = $("#kind").value;
  const body = {
    kind,
    search_url: $("#search_url").value.trim() || null,
    query: $("#query").value.trim() || null,
    location: $("#location").value.trim() || null,
    artifact: $("#artifact").value.trim() || null,
    max_pages: $("#max_pages").value ? Number($("#max_pages").value) : null,
  };
  try {
    const { job_id } = await api("/api/jobs", {
      method: "POST",
      body: JSON.stringify(body),
    });
    appendLog(`Job ${job_id} started\n`);
    streamJob(job_id);
  } catch (err) {
    appendLog(`Error: ${err.message}\n`);
  }
});

async function loadJobs() {
  const jobs = await api("/api/jobs");
  const ul = $("#jobs-list");
  ul.innerHTML = jobs.length
    ? jobs
        .map(
          (j) => `
      <li>
        <strong>${j.kind}</strong> — ${j.status}
        <div class="meta">${j.id} · exit ${j.exit_code ?? "—"}</div>
        <div class="meta">${j.command}</div>
      </li>`
        )
        .join("")
    : "<li>No jobs yet.</li>";
}

async function loadArtifacts() {
  const rows = await api("/api/artifacts");
  const tbody = $("#artifacts-table tbody");
  tbody.innerHTML = rows.length
    ? rows
        .map(
          (a) => `
      <tr>
        <td>${a.name}</td>
        <td>${a.kind}</td>
        <td>${formatBytes(a.size_bytes)}</td>
        <td>${a.modified || "—"}</td>
        <td><a class="dl" href="/api/artifacts/${encodeURIComponent(a.name)}">Download</a></td>
      </tr>`
        )
        .join("")
    : '<tr><td colspan="5">No artifacts in output dir.</td></tr>';
}

$("#refresh-jobs").addEventListener("click", loadJobs);
$("#refresh-artifacts").addEventListener("click", loadArtifacts);

loadStatus().catch((e) => {
  $("#status-grid").textContent = `Failed to load status: ${e.message}`;
});
syncFormMode();