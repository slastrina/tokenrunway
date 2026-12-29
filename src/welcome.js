// The welcome guide (SPEC.md §6.8): connect accounts, choose the label, alerts, agents, and
// iokig's other apps. Every choice is the real setting, saved as it's made, so any page can be
// skipped or the window closed at any point.
(async () => {
  const C = window.TRC;
  const { esc, ICON } = C;
  const { invoke, listen } = await C.api;
  const $ = (s) => document.querySelector(s);
  const PAGES = ['accounts', 'label', 'alerts', 'agents', 'apps'];
  const S = { page: 0, app: null, set: null, detected: null, busy: '', err: '', sent: false, agents: null, preview: null, msg: null, apps: null, asked: false };

  const os = () => S.app?.os;
  const place = () => (os() === 'windows' ? 'taskbar' : os() === 'linux' ? 'panel' : 'menu bar');
  const said = (e) => String(e?.message || e);
  const announce = (t) => { $('#live').textContent = t; };
  const row = (title, sub, end, cls = '') => `<div class="srow ${cls}"><span class="t"><b>${esc(title)}</b>${sub ? `<span>${esc(sub)}</span>` : ''}</span>${end}</div>`;
  const box = (rows) => `<div class="box">${rows}</div>`;
  const hint = (t) => `<p class="hint">${esc(t)}</p>`;
  const sw = (key, on, label) => `<button class="switch" role="switch" aria-checked="${!!on}" aria-label="${esc(label)}" data-act="set" data-v="${key}" data-k="${key}"></button>`;
  const done = (t) => `<span class="ok-l">${ICON.check(14)}${esc(t)}</span>`;
  const btn = (act, label, o = {}) => `<button class="btn s24${o.accent ? ' accent' : ''}" data-act="${act}" data-v="${esc(o.v || '')}" data-k="${act}-${esc(o.v || '')}"${o.off ? ' disabled' : ''}${o.name ? ` aria-label="${esc(o.name)}"` : ''}>${esc(label)}</button>`;

  // ---------- the pages ----------
  const LABELS = [['runway', 'Runway'], ['percent', '% left'], ['left', '$ left'], ['spend', '$ today'], ['none', 'Icon only']];
  const EXAMPLE = { runway: '1h 26m', percent: '22%', left: '$11.60', spend: '$58.40', none: '' };
  const MEANS = {
    runway: 'How long you can go on at this pace, or until the reset if you won’t run out.', percent: 'What’s left of the limit that’s closest to running out.',
    left: 'Dollars left where the limit has them, else % left.', spend: 'What today’s work would cost at API prices.', none: 'Just the icon. It still changes colour when a limit runs low.',
  };

  const VIEW = {
    accounts: {
      title: 'Welcome to Tokenrunway',
      text: () => `See how much is left of every AI plan and when it resets, from your ${place()}. Start by connecting the tools you’re already signed in to.`,
      html() {
        const have = S.app?.accounts || [];
        const found = (S.detected || []).filter((d) => !have.some((a) => a.provider === d.provider));
        const tile = (p, m) => `<span class="tile" style="--c:var(${C.providerVar(p)})" aria-hidden="true">${esc(m)}</span>`;
        const rows = have.map((a) => `<div class="srow">${tile(a.provider, a.mono)}<span class="t"><b>${esc(a.name)}</b><span>${esc(a.problem || a.plan || '')}</span></span>${done('Connected')}</div>`).join('')
          + found.map((d) => `<div class="srow">${tile(d.provider, d.mono)}<span class="t"><b>${esc(d.label)}</b><span>${esc(d.detail)}</span></span>${btn('connect', S.busy === d.kind ? 'Connecting…' : 'Connect', { v: d.kind, accent: true, off: !!S.busy, name: `Connect ${d.label}` })}</div>`).join('');
        return (S.detected === null ? hint('Looking for signed-in tools…') : rows ? box(rows) : box(row('No signed-in tools found', 'Add an account by logging in, or with a key', '')))
          + (S.err ? `<p class="err" role="alert">${esc(S.err)}</p>` : '')
          + `<div class="under"><p class="hint">Read-only: Tokenrunway never sends prompts, and keys stay in your system keychain.</p>${btn('add', 'Add another account…')}</div>`;
      },
      waiting: () => !(S.app?.accounts || []).length,
    },
    label: {
      title: 'What do you want to see?',
      text: () => (os() === 'windows'
        ? 'Click the icon in the taskbar for everything. Point at it for one number: choose which.'
        : `Click the icon in the ${place()} for everything. Beside it is one number: choose which.`),
      html() {
        const v = S.set.menubarLabel;
        return `<div class="seg" role="radiogroup" aria-label="Number to show">${LABELS.map(([id, l]) => `<button role="radio" aria-checked="${v === id}" tabindex="${v === id ? 0 : -1}" data-act="label" data-v="${id}" data-k="label-${id}">${l}</button>`).join('')}</div>`
          + hint(MEANS[v] || '') + '<div style="height:12px"></div>'
          + box(row('Blue', 'On track to last until the reset', done('On track'))
            + row('Amber', 'Getting tight', `<span class="ok-l" style="color:var(--warn-text)">${ICON.warn(13)}Tight</span>`)
            + row('Red', 'You’ll run out before the reset at this pace', `<span class="ok-l" style="color:var(--crit-text)">${ICON.crit(13)}Runs out</span>`));
      },
    },
    alerts: {
      title: 'Know before you run out',
      text: () => 'Tokenrunway forecasts from your own pace, and tells you while there’s still time to do something about it.',
      html() {
        const q = S.set.quietHours || {};
        return box(row('Running low', `At ${Math.round(S.set.warnAt)}% and ${Math.round(S.set.critAt)}% used`, sw('notifyThresholds', S.set.notifyThresholds, 'Notify when a limit runs low'))
          + row('Going to run out before the reset', 'From the forecast', sw('notifyProjection', S.set.notifyProjection, 'Notify when projected to run out'))
          + row('A limit has reset', '', sw('notifyReset', S.set.notifyReset, 'Notify when a limit resets'))
          + row('Quiet hours', `${q.from || '22:00'} to ${q.to || '08:00'}. What still applies comes after.`, `<button class="switch" role="switch" aria-checked="${!!q.on}" aria-label="Quiet hours" data-act="quiet" data-k="quiet"></button>`)
          + row('Try it', S.sent ? 'Nothing showed? Allow Tokenrunway in your system’s notification settings.' : 'Your system may ask you to allow notifications', btn('test', S.sent ? 'Send again' : 'Send a test')))
          + hint('Times and levels are in Settings → Notifications.');
      },
    },
    agents: {
      title: 'Let agents pause themselves',
      text: () => `Connected agents check what’s left as they work. When a limit gets to ${S.set.agentPauseLeft > 0 ? `${+S.set.agentPauseLeft}%` : 'your pause point'} left they finish the edit, wait for the reset, and carry on. This is optional.`,
      html() {
        const A = S.agents;
        if (!A) return S.err ? `<p class="err">${esc(S.err)}</p>` : hint('Looking for agent apps…');
        if (S.preview) {
          const p = S.preview, act = { create: 'New file', edit: 'Edit', delete: 'Remove' };
          return box(`<div class="srow stack"><span class="t"><b>${esc(p.part === 'mcp' ? `This connects ${p.name}` : `This holds ${p.name}’s tool calls at the pause point`)}</b><span>Files you already have are backed up next to them first. Nothing else in them changes.</span></span>`
            + p.files.map((f) => `<div class="ag-file"><span><b>${act[f.action] || esc(f.action)}</b> <span class="ag-path">${esc(f.path)}</span></span><div class="ag-diff">${f.diff.map((l) => `<div class="${l[0] === '+' ? 'add' : l[0] === '-' ? 'del' : ''}">${esc(l)}</div>`).join('')}</div></div>`).join('')
            + `<div class="ag-btns">${btn('ag-cancel', 'Cancel', { off: !!S.busy })}${btn('ag-confirm', 'Confirm', { accent: true, off: !!S.busy })}</div></div>`);
        }
        const shown = A.harnesses.filter((h) => h.installed || h.connected);
        const rows = shown.map((h) => {
          const m = S.msg?.id === h.id ? S.msg.text : '';
          return row(h.name, m || `Watches ${h.watches} limits`, h.connected ? done('Connected') : btn('agent', 'Connect', { v: `${h.id}:mcp`, accent: true, off: !!S.busy, name: `Connect ${h.name}` }))
            + (h.connected && h.enforce ? row('Hold tool calls', 'Refuses its tool calls at the pause point, so it can’t work on past it', h.enforceOn ? done('On') : btn('agent', 'Turn on', { v: `${h.id}:enforce`, off: !!S.busy }), 'sub') : '');
        }).join('');
        return (A.warning ? `<p class="err">${esc(A.warning)}</p>` : '') + box(rows || row('No agent apps found', 'Claude Code, Codex, Gemini CLI, Cursor, VS Code and opencode can be connected later', ''))
          + hint('You see every file change before it’s made. The pause point is in Settings → Agents.');
      },
    },
    apps: {
      title: 'You’re all set',
      text: () => `Click the icon in the ${place()} to see what’s left. Right-click it for the dashboard, Settings and this guide.`,
      html() {
        const pic = (a) => (PICS.has(a.id) ? `<img class="app-pic" src="apps/${a.id}.png" alt="">` : `<span class="app-pic letter" aria-hidden="true">${esc(a.name.slice(0, 1))}</span>`);
        const apps = S.apps || [], lead = apps.find((a) => a.id === 'pakyard'), rest = apps.filter((a) => a !== lead).slice(0, 5);
        return box(row('Start at login', '', sw('startAtLogin', S.set.startAtLogin, 'Start at login'))
          + row('Check for updates once a day', '', sw('updateCheck', S.set.updateCheck, 'Check for updates once a day')))
          + (apps.length ? '<div class="more-h"><h2>Discover more from iokig</h2><button class="link" data-act="site" data-k="site">iokig.com</button></div>' : '')
          + (lead ? `<button class="lead" data-act="app" data-v="pakyard" data-k="app-pakyard">${pic(lead)}<span class="t"><b>${esc(lead.name)}</b><span>Keeps every app on your computer up to date, Tokenrunway too.</span></span><span class="get">Get</span></button>` : '')
          + (rest.length ? `<div class="others">${rest.map((a) => `<button data-act="app" data-v="${esc(a.id)}" data-k="app-${esc(a.id)}" title="${esc(a.description)}">${pic(a)}<span>${esc(a.name)}</span></button>`).join('')}</div>` : '');
      },
    },
  };
  // An app newer than this version has no picture here, so it gets its first letter.
  const PICS = new Set(['pakyard', 'rattleboard', 'slotload', 'third-eye', 'caffeinate-menubar', 'undernotch']);

  // ---------- the moving picture ----------
  const bar = (label, click) => `<div class="d-bar"><span class="d-dot"></span><span class="d-dot"></span><span class="d-tray${click ? ' click' : ''}"><img src="apps/tokenrunway.png" alt=""><b>${esc(label)}</b></span><span class="d-clock">${C.clock(new Date().setHours(9, 41, 0, 0))}</span></div>`;
  const win = (name, pct, colour, sub) => `<div class="d-win" style="--w:${pct}%;--k:${colour}"><span>${name}</span><b>${pct}%</b><i></i><small>${sub}</small></div>`;
  const note = (title, text, cls = '') => `<div class="d-note ${cls}"><img src="apps/tokenrunway.png" alt=""><span><b>${title}</b><span>${text}</span></span></div>`;
  function scene() {
    const label = EXAMPLE[S.set?.menubarLabel] ?? EXAMPLE.runway;
    const pop = `<div class="d-pop">${win('Claude 5-hour', 78, '#ff6b75', 'Runs out 1h 15m before the reset')}${win('Codex weekly', 31, '#7cc4fa', 'On track')}</div>`;
    switch (PAGES[S.page]) {
      case 'alerts': return bar(label) + note('Claude 5-hour is at 75%', 'Runs out 1h 15m before the reset.') + note('Codex weekly has reset', 'You have the full week again.', 'two');
      case 'agents': return bar(label) + '<div class="d-term"><div>● Editing checkout.ts</div><div class="a l2">⏸ Tokenrunway: 10% left. Waiting for the reset</div><div class="g l3">✓ 5-hour limit has reset</div><div class="l4">● Carrying on with checkout.ts</div></div>';
      default: return bar(label, true) + pop;
    }
  }
  let drawn = '';
  function drawDemo() {
    const s = scene();
    if (s !== drawn) { drawn = s; $('#demo').innerHTML = s; } // unchanged, it keeps playing
  }

  // ---------- drawing and moving between pages ----------
  function render() {
    if (!S.set) return;
    const v = VIEW[PAGES[S.page]], last = S.page === PAGES.length - 1;
    const k = document.activeElement?.dataset?.k;
    $('#title').textContent = v.title;
    $('#text').textContent = v.text();
    $('#controls').innerHTML = v.html();
    if (k) document.querySelector(`[data-k="${CSS.escape(k)}"]`)?.focus({ preventScroll: true });
    $('#back').hidden = S.page === 0;
    $('#next').textContent = last ? 'Done' : v.waiting?.() ? 'Skip' : 'Continue';
    $('#dots').innerHTML = PAGES.map((_, i) => `<i class="${i === S.page ? 'on' : ''}"></i>`).join('');
    $('#dots').setAttribute('aria-label', `Step ${S.page + 1} of ${PAGES.length}`);
    drawDemo();
  }
  function go(n) {
    S.page = Math.max(0, Math.min(PAGES.length - 1, n));
    S.err = ''; S.preview = null; S.msg = null;
    render();
    $('.page').scrollTop = 0;
    $('#title').focus();
    if (PAGES[S.page] === 'agents' && !S.agents) loadAgents();
    if (PAGES[S.page] === 'apps') loadApps();
  }

  // ---------- doing things ----------
  async function save(patch) {
    try { S.set = await invoke('set_settings', { patch }); S.err = ''; } catch (e) { S.err = said(e); }
    render();
  }
  async function detect() {
    try { S.detected = await invoke('list_detected'); } catch { S.detected = []; }
    render();
  }
  async function connect(kind) {
    const d = S.detected.find((x) => x.kind === kind);
    if (!d) return;
    S.busy = kind; S.err = ''; render();
    try {
      const a = await invoke('add_account', { provider: d.provider, method: kind === 'aws' ? 'aws' : 'cli', label: null, key: null, profile: null });
      S.app = await invoke('get_state');
      announce(`${a?.name || d.label} is connected`);
    } catch (e) { S.err = said(e); }
    S.busy = ''; render();
  }
  async function loadAgents() {
    try { S.agents = await invoke('agents_list'); } catch (e) { S.err = said(e); }
    render();
  }
  async function askAgent(v) {
    const [id, part] = v.split(':');
    const h = S.agents.harnesses.find((x) => x.id === id);
    S.busy = v; S.msg = null; render();
    try {
      const p = await invoke('agents_preview', { id, part, on: true });
      if (p.files.length) S.preview = { id, part, name: h.name, files: p.files, token: p.token };
      else S.msg = { id, text: 'Already set up that way.' };
    } catch (e) { S.msg = { id, text: said(e) }; }
    S.busy = ''; render();
  }
  async function confirmAgent() {
    const p = S.preview;
    S.busy = p.id; render();
    try {
      S.agents = await invoke('agents_apply', { id: p.id, part: p.part, on: true, token: p.token });
      S.msg = { id: p.id, text: `Done. ${S.agents.harnesses.find((x) => x.id === p.id)?.note || ''}` };
    } catch (e) { S.msg = { id: p.id, text: said(e) }; }
    S.preview = null; S.busy = '';
    announce(S.msg.text); render();
  }
  async function loadApps() {
    if (S.asked) return;
    S.asked = true;
    // The list this version came with at once, then the present one.
    for (const fresh of [false, true]) {
      try {
        const now = await invoke('more_apps', { fresh });
        if (JSON.stringify(now) !== JSON.stringify(S.apps)) { S.apps = now; render(); }
      } catch { /* keep what's there */ }
    }
  }

  document.addEventListener('click', (e) => {
    const t = e.target.closest('[data-act]');
    if (!t || t.disabled) return;
    const { act, v } = t.dataset;
    switch (act) {
      case 'connect': connect(v); break;
      case 'add': invoke('open_add_account'); break;
      case 'label': save({ menubarLabel: v }); break;
      case 'set': save({ [v]: !S.set[v] }); break;
      case 'quiet': save({ quietHours: { ...S.set.quietHours, on: !S.set.quietHours?.on } }); break;
      case 'test': invoke('test_notification'); S.sent = true; render(); break;
      case 'agent': askAgent(v); break;
      case 'ag-cancel': S.preview = null; render(); break;
      case 'ag-confirm': confirmAgent(); break;
      case 'app': invoke('open_more_app', { id: v }); break;
      case 'site': invoke('open_site'); break;
    }
  });
  $('#back').addEventListener('click', () => go(S.page - 1));
  $('#next').addEventListener('click', () => (S.page === PAGES.length - 1 ? invoke('close_welcome') : go(S.page + 1)));
  document.addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && !e.target.closest('button, input, select')) $('#next').click();
  });

  listen('tr://state', ({ payload }) => {
    S.app = payload;
    if (payload.settings) S.set = payload.settings;
    C.setOs(payload.os);
    render();
  });
  listen('tr://welcome-page', ({ payload }) => { if (payload) go(PAGES.indexOf(payload)); });
  // Back from signing in to a tool in a terminal or browser: look again.
  addEventListener('focus', () => { if (PAGES[S.page] === 'accounts' && S.detected && !S.busy) detect(); });

  try {
    S.app = await invoke('get_state');
    S.set = await invoke('get_settings');
    C.setOs(S.app.os);
    const page = C.q.get('page') || await invoke('take_welcome_page');
    go(Math.max(0, PAGES.indexOf(page)));
    detect();
  } catch (e) { $('#title').textContent = 'Couldn’t start the guide'; $('#text').textContent = said(e); }
})();
