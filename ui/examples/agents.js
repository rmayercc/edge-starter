// Agent sessions: GitHub Copilot, Hermes and Claude Code. What's working,
// what's waiting on you, and how full each context is. Tap a row to open that
// session in its app. See src-tauri/src/examples/agents.rs.
(() => {
  const card = document.getElementById("agents");
  const body = card.querySelector(".body");
  const totals = card.querySelector(".ag-totals");
  const { invoke, esc } = window.ex;
  const STATE = { needsYou: "Needs you", working: "Working", idle: "Idle" };
  let groups = null;
  let shown = "";

  // Context heat: green, through orange, to red. 60% is the limit to stay
  // under, so it's already fully red a little before that.
  const GREEN_TO = 20, ORANGE_AT = 40, RED_FROM = 55; // % of the window
  const GREEN = [74, 222, 128], ORANGE = [251, 146, 60], RED = [239, 68, 68];
  function heat(pct) {
    const mix = (a, b, t) => `rgb(${a.map((v, i) => Math.round(v + (b[i] - v) * Math.min(1, Math.max(0, t)))).join(" ")})`;
    return pct < ORANGE_AT ? mix(GREEN, ORANGE, (pct - GREEN_TO) / (ORANGE_AT - GREEN_TO)) : mix(ORANGE, RED, (pct - ORANGE_AT) / (RED_FROM - ORANGE_AT));
  }

  const size = (n) => (n >= 999500 ? `${+(n / 1e6).toFixed(1)}M` : `${Math.round(n / 1000)}k`);
  function ago(ms) {
    const m = Math.floor((Date.now() - ms) / 60000);
    return m < 1 ? "now" : m < 60 ? `${m} min` : m < 1440 ? `${Math.floor(m / 60)} hr` : `${Math.floor(m / 1440)} d`;
  }

  function context(s) {
    if (!s.tokens || !s.limit) return `<div class="ag-ctx">No context yet</div>`;
    const pct = Math.round((100 * s.tokens) / s.limit);
    return `<div class="ag-ctx"><p><b>${pct}%</b>${size(s.tokens)} of ${size(s.limit)}</p>
      <div class="ag-bar"><i style="width:${Math.min(100, pct)}%;--heat:${heat(pct)}"></i></div></div>`;
  }

  const row = (g, s) => `
    <button class="ag-row ${s.state}" data-app="${g.key}" data-id="${esc(s.id)}">
      <span class="ag-state"><b>${STATE[s.state]}</b>${ago(s.at)}</span>
      <span class="ag-what"><span class="title">${s.child ? "<i>↳</i> " : ""}${esc(s.title)}</span><small>${esc(s.note || s.place)}</small></span>
      ${context(s)}
    </button>`;

  function draw() {
    if (!groups) return;
    const count = (state) => groups.flatMap((g) => g.sessions).filter((s) => s.state === state).length;
    const waiting = count("needsYou");
    const where = groups.filter((g) => g.sessions.some((s) => s.state === "needsYou")).map((g) => g.name).join(", ");
    totals.innerHTML = `<b class="${waiting ? "ask" : ""}">${waiting}</b> waiting on you${where && ` in ${where}`} · <b>${count("working")}</b> working`;
    const html = groups.map((g) => {
      // A finished sub-session has already reported to the one that started it.
      const rows = g.sessions.filter((s) => !(s.child && s.state === "idle"));
      const folded = g.sessions.length - rows.length;
      const about = [...new Set(g.sessions.map((s) => s.place).filter(Boolean))];
      if (folded) about.push(`${folded} finished sub-session${folded > 1 ? "s" : ""}`);
      const sub = g.error ? `<span class="ag-error">${esc(g.error)}</span>` : `<span>${g.sessions.length ? esc(about.join(" · ")) : "Nothing in the last day"}</span>`;
      return `<h2 class="ag-group">${g.name}${sub}</h2>${rows.map((s) => row(g, s)).join("")}`;
    }).join("");
    // Leave the rows alone when nothing changed, so a tap never loses its target.
    if (html === shown) return;
    shown = html;
    const top = body.querySelector(".ag-scroll")?.scrollTop ?? 0;
    body.innerHTML = `<div class="ag-scroll">${html}</div>`;
    body.querySelector(".ag-scroll").scrollTop = top;
  }

  async function refresh() {
    try {
      groups = await invoke("agent_sessions");
      draw();
    } catch (err) {
      if (!groups) body.innerHTML = `<p class="sub">${esc(String(err))}</p>`;
    }
  }

  body.onclick = (e) => {
    const btn = e.target.closest(".ag-row");
    if (btn) invoke("agent_open", { app: btn.dataset.app, id: btn.dataset.id }).catch((err) => { totals.textContent = String(err); });
  };

  window.ex.every(5000, refresh);
})();
