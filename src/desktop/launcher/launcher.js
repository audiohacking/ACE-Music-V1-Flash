// This page has native setup access. The existing music web page does not.
const { invoke } = window.__TAURI__.core;
const $ = (id) => document.getElementById(id);
Object.assign(STRINGS, launcherTranslations);
let language = preferredLanguage(Object.keys(STRINGS), 'language');
const t = (key, values = {}) =>
  (STRINGS[language][key] ?? STRINGS.en[key] ?? key).replace(/\{(\w+)\}/g, (_, name) => values[name] ?? '');
// What the native side reports, in this page's language where it is a known message.
const localize = (message) => nativeText(message, t);

const STEPS = ['computer', 'configuration', 'models', 'launch'];
const SWITCHES = ['low_vram', 'split_vocab', 'decoder_half'];
const PRECISIONS = ['bf16', 'int8', 'int4', 'fp8', 'mxfp8'];
const gib = (bytes) => bytes / 2 ** 30;
const element = (tag, className, text) => {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text != null) node.textContent = text;
  return node;
};
let polling = false;
let problem = null;         // why the start stopped, as the native side reported it
let lastLine = '';          // the latest line of the setup log
let started = 0;            // when the current launch began, for the elapsed time
let reached = 0;            // the furthest step the user has seen
let onboarding = null;      // what the native side found: computer, recommendation, saved settings
let inspection = null;      // what the chosen models folder holds
// On Apple silicon only streamed or staged is chosen: MLX quantizes the language model
// when it loads it, and the memory switches belong to the NVIDIA runtime.
const mlx = () => onboarding?.recommended?.runtime === 'mlx';

// ---- the rail and the pages ----

function go(step) {
  const index = STEPS.indexOf(step);
  reached = Math.max(reached, index);
  const launching = step === 'launch';
  STEPS.forEach((name, position) => {
    $(`page-${name}`).hidden = name !== step;
    const entry = document.querySelector(`#steps [data-step="${name}"]`);
    entry.classList.toggle('current', position === index);
    entry.classList.toggle('done', position < index);
    // Steps already seen can be returned to; nothing can be changed while it starts.
    entry.querySelector('button').disabled = launching || position > reached || name === 'launch';
  });
  $(`page-${step}`).querySelector('.body').scrollTop = 0;
  if (step === 'models') {
    // The models page offers the local copy first: discovery is part of setup.
    // Entering the page also re-checks the folder, so facts are never stale —
    // however they changed (copy, download, manual placement).
    $('peer-card').hidden = false;
    peerScan();
    inspect().catch(() => {});
  }
}

// ---- launch: the environment setup and the service start ----

function elapsed() {
  if (!polling) return;
  const seconds = Math.floor((Date.now() - started) / 1000);
  $('elapsed').textContent = `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, '0')}`;
  setTimeout(elapsed, 1000);
}

function showProgress() {
  go('launch');
  $('launch-title').textContent = t('title.preparing');
  $('description').textContent = t('description');
  $('message').textContent = t('starting');
  problem = null;
  lastLine = '';
  $('status-card').hidden = false;
  $('error-card').hidden = true;
  $('log-box').open = false;
}

function showError(error) {
  go('launch');
  $('launch-title').textContent = t('title.attention');
  $('description').textContent = t('attention.lead');
  problem = error;
  $('error-text').textContent = localize(error);
  $('status-card').hidden = true;
  $('error-card').hidden = false;
  $('log-box').open = Boolean($('log').textContent);
  polling = false;
}

async function begin(command, parameters) {
  showProgress();
  try {
    await invoke(command, parameters);
    if (!polling) {
      polling = true;
      started = Date.now();
      elapsed();
      await poll();
    }
  } catch (error) {
    showError(String(error));
  }
}

async function poll() {
  try {
    const state = await invoke('setup_status');
    const log = $('log');
    const follow = log.scrollTop + log.clientHeight >= log.scrollHeight - 8;
    log.textContent = state.lines.join('\n');
    if (follow) log.scrollTop = log.scrollHeight;
    lastLine = state.lines.at(-1) || '';
    $('message').textContent = lastLine ? localize(lastLine) : t('starting');
    if (state.error) {
      showError(state.error);
      return;
    }
    if (state.ready) {
      // The music page starts in a language chosen here, once per new choice; afterwards it
      // keeps its own saved choice.
      let sent = null;
      try { sent = localStorage.getItem('language-sent'); } catch { /* Storage is optional. */ }
      const chosen = sent !== chosenLanguage() ? chosenLanguage() : null;
      await invoke('open_studio', { language: chosen });
      try { if (chosen) localStorage.setItem('language-sent', chosen); } catch { /* Storage is optional. */ }
      polling = false;
      return;
    }
    setTimeout(poll, 300);
  } catch (error) {
    showError(String(error));
  }
}

// ---- the interface language ----

// The language picked on this page, or null while the page follows the system.
function chosenLanguage() {
  let saved = null;
  try { saved = localStorage.getItem('language'); } catch { /* Storage is optional. */ }
  return Object.hasOwn(STRINGS, saved ?? '') ? saved : null;
}

// Put every text on the page in the current language, including what is already shown.
function applyLanguage() {
  document.documentElement.lang = language === 'zh' ? 'zh-CN' : language;
  document.documentElement.dir = language === 'ar' ? 'rtl' : 'ltr';
  document.querySelectorAll('[data-text]').forEach((node) => { node.textContent = t(node.dataset.text); });
  $('language').value = language;
  $('language').setAttribute('aria-label', t('language'));
  $('token').placeholder = t('download.token');
  $('models').placeholder = t('models.placeholder');
  $('peer-token').placeholder = t('peer.token_ph');
  $('peer-manual').placeholder = t('peer.manual_ph');
  if (onboarding) {
    showHardware();
    showPlan();
    showModels();
    if (!downloading) showOffer();
  }
  if (!$('page-launch').hidden) {
    $('launch-title').textContent = t(problem ? 'title.attention' : 'title.preparing');
    $('description').textContent = t(problem ? 'attention.lead' : 'description');
    if (problem) $('error-text').textContent = localize(problem);
    else $('message').textContent = lastLine ? localize(lastLine) : t('starting');
  }
}

function setLanguage(code) {
  language = code;
  try { localStorage.setItem('language', code); } catch { /* Storage is optional. */ }
  applyLanguage();
}

for (const [code, name] of Object.entries(LANGUAGE_NAMES)) {
  if (Object.hasOwn(STRINGS, code)) $('language').append(new Option(name, code));
}
// The native side keeps the choice too: its menus and dialogs follow it, and it is there when
// this page's storage is not.
$('language').addEventListener('change', () => {
  setLanguage($('language').value);
  invoke('set_language', { language }).catch(() => {});
});

// ---- this computer ----

function note(list, text, kind) {
  list.append(element('li', kind, text));
}

// One line of a card: what it is on the left, what was found on the right.
function fact(list, name, value, kind) {
  list.append(element('dt', '', name), element('dd', kind, value));
}

const shortName = (name) => name.replace(/^NVIDIA\s+/i, '').replace(/^GeForce\s+/i, '');

function showHardware() {
  const { hardware, recommended } = onboarding;
  const gpu = hardware.gpus[0];
  const notes = $('computer-notes');
  const facts = $('facts');
  notes.replaceChildren();
  facts.replaceChildren();
  $('vram').hidden = true;
  $('tier').hidden = true;
  if (!gpu) {
    $('gpu-name').textContent = t('hardware.none');
    note(notes, t('hardware.none.detail'));
  } else {
    const total = gib(gpu.total_bytes);
    $('gpu-name').textContent = shortName(gpu.name);
    if (recommended && !mlx()) {
      $('tier').hidden = false;
      $('tier').textContent = t(hardware.simulated ? 'tier.simulated' : 'tier', { tier: recommended.tier });
    }
    if (gpu.free_bytes != null && gpu.total_bytes > 0) {
      const used = gib(gpu.total_bytes - gpu.free_bytes);
      $('vram').hidden = false;
      $('vram-used').style.width = `${Math.min(100, (used / total) * 100)}%`;
      $('vram-used-text').textContent = t('hardware.used', { used: used.toFixed(1) });
      $('vram-free-text').textContent = t('hardware.free', { free: gib(gpu.free_bytes).toFixed(1) });
      if (used > 2) note(notes, t('other.programs', { used: used.toFixed(1) }), 'warning');
    }
    fact(facts, t(hardware.unified_memory ? 'hardware.unified' : 'hardware.vram'), `${total.toFixed(1)} GiB`);
    if (gpu.driver) fact(facts, t('hardware.driver'), gpu.driver);
  }
  hardware.gpus.slice(1).forEach((other) =>
    fact(facts, t('hardware.other'), `${shortName(other.name)} · ${Math.round(gib(other.total_bytes))} GiB`));
  if (hardware.ram_bytes) fact(facts, t('hardware.memory'), `${Math.round(gib(hardware.ram_bytes))} GiB`);
  fact(facts, t('hardware.system'), `${hardware.os} ${hardware.arch}`);
  if (recommended && !recommended.supported) note(notes, t('plan.unsupported'), 'warning');
}

// ---- how the models will run ----

// The choices as the form shows them, and the same from a plan or a saved launch object.
const choicesOf = (source) => (mlx() ? { staged: Boolean(source.staged) } : {
  precision: source.precision,
  staged: Boolean(source.staged),
  ...Object.fromEntries(SWITCHES.map((name) => [name, Boolean(source[name])])),
});
const radio = (name) => document.querySelector(`input[name="${name}"]:checked`)?.value;
const setRadio = (name, value) => {
  const input = document.querySelector(`input[name="${name}"][value="${value}"]`);
  if (input) input.checked = true;
};

function formChoices() {
  if (mlx()) return { staged: radio('staged') === 'true' };
  return {
    precision: radio('precision'),
    staged: radio('staged') === 'true',
    ...Object.fromEntries(SWITCHES.map((name) => [name, $(name).checked])),
  };
}

function fillForm(choices) {
  if (choices.precision) setRadio('precision', choices.precision);
  setRadio('staged', String(choices.staged));
  SWITCHES.forEach((name) => { $(name).checked = Boolean(choices[name]); });
}

const sameChoices = (a, b) => JSON.stringify(a) === JSON.stringify(b);
const generation = (staged) => t(staged ? 'short.staged' : 'short.streamed');

function showPlan() {
  const plan = onboarding.recommended;
  const notes = $('notes');
  const facts = $('plan-facts');
  notes.replaceChildren();
  facts.replaceChildren();
  if (!plan) {
    $('plan-origin').textContent = t('origin.default');
    $('plan-title').textContent = t('plan.none.title');
    $('plan-text').textContent = t('plan.none');
    $('adjust').hidden = true;
    $('reset').hidden = true;
    return;
  }
  const chosen = formChoices();
  const recommended = choicesOf(plan);
  const same = sameChoices(chosen, recommended);
  const switches = SWITCHES.filter((name) => chosen[name]).map((name) => t(`switch.${name}`));
  const chip = mlx() ? '.mlx' : '';
  $('plan-origin').textContent = t(same ? 'origin.recommended' : 'origin.yours');
  $('plan-origin').classList.toggle('accent', same);
  $('plan-title').textContent = mlx()
    ? generation(chosen.staged)
    : `${chosen.precision.toUpperCase()} · ${generation(chosen.staged)}`;
  $('plan-text').textContent = same
    ? t(`plan.recommended${chip}`, { tier: plan.tier })
    : t(`plan.yours${chip}`, { tier: plan.tier, precision: plan.precision.toUpperCase(), generation: generation(plan.staged) });
  fact(facts, t('choice.precision'), t(mlx() ? 'precision.mlx' : `precision.${chosen.precision}`));
  fact(facts, t('choice.generation'), t(chosen.staged ? 'generation.staged' : 'generation.streamed'));
  if (!mlx()) fact(facts, t('choice.memory'), switches.length ? switches.join(t('separator')) : t('switch.none'));
  if (same) {
    fact(facts, t('basis'), t(`basis.${plan.basis}.badge${chip}`));
    if (plan.basis !== 'measured') note(notes, t(`basis.${plan.basis}${chip}`));
    if (mlx() && plan.staged) note(notes, t('plan.slow.mlx'));
  }
  $('reset').hidden = same;
  $('generation-note').textContent = t(chosen.staged ? 'generation.staged' : 'generation.streamed');
  if (mlx()) return;
  // Under the choices, what the selected one means.
  const missing = Boolean(inspection?.exists && !inspection.precisions.includes(chosen.precision));
  $('precision-note').textContent = t(`precision.${chosen.precision}`) + (missing ? ` ${t('mark.missing')}` : '');
  $('precision-note').classList.toggle('warning', missing);
}

function fillPrecisions() {
  const list = $('precisions');
  const current = radio('precision');
  list.replaceChildren();
  for (const precision of PRECISIONS) {
    const label = element('label', 'pill');
    const input = element('input');
    input.type = 'radio';
    input.name = 'precision';
    input.value = precision;
    label.append(input, element('span', '', precision.toUpperCase()));
    if (onboarding.recommended?.precision === precision) label.classList.add('recommended');
    if (inspection?.exists && !inspection.precisions.includes(precision)) label.classList.add('absent');
    list.append(label);
  }
  if (current) setRadio('precision', current);
}

// ---- model files ----

function showModels() {
  const list = $('models-status');
  const notes = $('models-notes');
  list.replaceChildren();
  notes.replaceChildren();
  // MLX starts at 4 bits, from lm-mlx-4bit or from the full-precision lm, and always
  // decodes with the draft model. Other runtimes need one of the lm folders.
  const lm = mlx()
    ? Boolean(inspection?.precisions.includes('bf16') || inspection?.mlx?.includes('int4'))
    : Boolean(inspection?.precisions.length);
  // Client-only setup needs no local models: the paired node generates.
  const ready = Boolean(clientChoice)
    || (Boolean(inspection?.complete) && lm && (!mlx() || inspection.drafter));
  if (!inspection) {
    note(notes, t('models.none'));
  } else if (!inspection.exists) {
    note(notes, t('models.absent'), 'warning');
  } else {
    const found = (ok) => [t(ok ? 'models.found' : 'models.missing'), ok ? '' : 'warning'];
    if (mlx()) {
      fact(list, t('models.lm'), ...found(lm));
      fact(list, t('models.drafter'), ...found(inspection.drafter));
    } else {
      fact(list, t('models.lm'),
        lm ? inspection.precisions.map((name) => name.toUpperCase()).join(' · ') : t('models.missing'),
        lm ? '' : 'warning');
    }
    fact(list, t('models.dit'), ...found(inspection.dit));
    fact(list, t('models.decoder'), ...found(inspection.decoder));
    if (!lm) note(notes, t(mlx() ? 'models.lm.none.mlx' : 'models.lm.none'), 'warning');
    if (mlx() && !inspection.drafter) note(notes, t('models.drafter.none'), 'warning');
    const wanted = onboarding.recommended && !mlx() ? formChoices().precision : null;
    if (wanted && inspection.loads && inspection.loads !== wanted) {
      note(notes, inspection.loads === 'bf16'
        ? t('models.oversize', { wanted: wanted.toUpperCase() })
        : t('models.substitute', { wanted: wanted.toUpperCase(), loads: inspection.loads.toUpperCase() }), 'warning');
    }
  }
  $('begin').disabled = !ready;
  $('begin-hint').textContent = clientChoice
    ? t('begin.hint.client')
    : ready ? t('begin.hint.ready') : t('begin.hint.models');
}

async function inspect() {
  const path = $('models').value.trim();
  inspection = path
    ? await invoke('inspect_models', { path, precision: onboarding.recommended && !mlx() ? formChoices().precision : null })
    : null;
  fillPrecisions();
  if (onboarding.recommended) showPlan();
  showModels();
  askOffer();
}

// ---- copy from a local node ----
// Discovery is an option here and recommends itself: when a node on the network has
// the files, copying beats downloading. A token, once given for an address, is
// remembered so a re-setup does not ask again.
let peerSource = null;
let peerToken = '';
let peerSelected = new Set();
let peerCopying = false;
let clientChoice = null;   // client-only: this Mac keeps app and library, the node generates

const peerTokenKey = (source) => `peer-token-${source}`;

function rememberPeerToken(source, token) {
  try { localStorage.setItem(peerTokenKey(source), token); } catch { /* storage is optional */ }
}

function recalledPeerToken(source) {
  try { return localStorage.getItem(peerTokenKey(source)) || ''; } catch { return ''; }
}

async function peerScan() {
  let state;
  try { state = await invoke('peer_scan'); } catch { return; }
  const list = $('peer-list');
  list.replaceChildren();
  const peers = state.peers || [];
  $('peer-count').textContent = peers.length ? t('peer.count', { count: peers.length }) : '';
  $('peer-recommended').hidden = peers.length === 0;
  if (!state.enabled) {
    // The beacon could not start here — say so instead of pretending the network is
    // empty; the manual address below still works.
    list.append(element('p', 'dim', t('peer.discovery_off')));
  } else if (!peers.length) {
    list.append(element('p', 'dim', t('peer.none')));
  }
  for (const peer of peers) {
    const row = element('button', 'peer-row');
    row.append(element('span', '', peer.name || peer.id.slice(0, 8)));
    const facts = [];
    if (peer.mem_gib) facts.push(`${peer.mem_gib} GiB`);
    if (!peer.lan) facts.push(t('peer.no_lan'));
    if (facts.length) row.append(element('small', '', facts.join(' · ')));
    row.onclick = () => usePeer(`http://${peer.address}:${peer.port}`);
    list.append(row);
  }
}

function usePeer(source) {
  peerSource = source;
  peerToken = recalledPeerToken(source);
  peerSelected = new Set();
  $('peer-panel').hidden = false;
  $('peer-token').value = peerToken;
  $('peer-models').hidden = true;
  $('peer-progress').hidden = true;
  $('peer-copy').disabled = true;
  $('peer-client').disabled = !peerToken;
  $('peer-check').disabled = false;
  if (peerToken) peerCheck();
  else $('peer-token').focus();
}

async function peerCheck() {
  const token = $('peer-token').value.trim();
  if (!token || !peerSource) return;
  peerToken = token;
  $('peer-check').disabled = true;
  $('peer-status').textContent = '';
  try {
    const catalog = await invoke('peer_catalog', { source: peerSource, token });
    renderPeerModels(catalog);
    rememberPeerToken(peerSource, token);
    $('peer-client').disabled = false;
  } catch (error) {
    $('peer-progress').hidden = false;
    $('peer-status').textContent = localize(String(error.message ?? error));
  } finally {
    $('peer-check').disabled = false;
  }
}

function renderPeerModels(catalog) {
  const box = $('peer-models');
  box.replaceChildren();
  peerSelected = new Set();
  const roots = (catalog.roots || []).filter((root) => root.kind === 'models');
  if (!roots.length) box.append(element('p', 'dim', t('peer.empty')));
  for (const root of roots) {
    for (const item of root.items || []) {
      // The copy endpoint takes {root, item, revision, files}; the catalog calls the
      // item "name" and keeps the root at the root level — map between the shapes.
      const selection = { root: root.kind, item: item.name, revision: item.revision ?? null, files: item.files || [] };
      const row = element('label', 'peer-item');
      const check = element('input');
      check.type = 'checkbox';
      check.checked = true;
      peerSelected.add(selection);
      check.onchange = () => {
        if (check.checked) peerSelected.add(selection); else peerSelected.delete(selection);
        $('peer-copy').disabled = peerSelected.size === 0;
      };
      row.append(check, element('span', 'grow', item.name), element('small', '', amount(item.bytes || 0)));
      box.append(row);
    }
  }
  box.hidden = false;
  $('peer-copy').disabled = peerSelected.size === 0;
}

$('peer-rescan').onclick = () => peerScan();
$('peer-manual-go').onclick = () => {
  const raw = $('peer-manual').value.trim().replace(/\/+$/, '');
  if (!raw) return;
  // A hostname is enough: the scheme and the service's default port are implied.
  const withScheme = /^https?:\/\//.test(raw) ? raw : `http://${raw}`;
  const value = /^https?:\/\/[^/:]+:\d+/.test(withScheme) ? withScheme : `${withScheme}:23765`;
  if (/^https?:\/\/[A-Za-z0-9.\-]+:\d+$/.test(value)) usePeer(value);
};
$('peer-check').onclick = () => peerCheck().catch(() => {});
$('peer-copy').onclick = () => peerCopyGo();
// Client-only: this Mac keeps the app and library; generation runs on this node.
$('peer-client').onclick = () => {
  const token = $('peer-token').value.trim() || peerToken;
  if (!peerSource || !token) return;
  peerToken = token;
  rememberPeerToken(peerSource, token);
  clientChoice = {
    source: peerSource,
    name: (currentPeer && currentPeer.name) || peerSource,
    id: (currentPeer && currentPeer.id) || '',
    token,
  };
  $('peer-status').textContent = t('peer.client_chosen', { name: clientChoice.name });
  showModels();
};

async function peerCopyGo() {
  if (!peerSource || peerSelected.size === 0) return;
  const path = $('models').value.trim();
  // An empty or relative folder once meant a copy into the app's working directory;
  // the destination must be absolute, checked here and again natively.
  if (!path || !(path.startsWith('/') || /^[A-Za-z]:[\\/]/.test(path))) {
    $('peer-progress').hidden = false;
    $('peer-status').textContent = t('peer.no_folder');
    return;
  }
  $('peer-copy').disabled = true;
  $('peer-progress').hidden = false;
  $('peer-errors').replaceChildren();
  peerCopying = true;
  try {
    await invoke('peer_copy', { source: peerSource, token: peerToken, items: [...peerSelected], path });
    followPeerCopy();
  } catch (error) {
    peerCopying = false;
    $('peer-status').textContent = localize(String(error.message ?? error));
    $('peer-copy').disabled = false;
  }
}

function followPeerCopy() {
  const tick = async () => {
    let state;
    try { state = await invoke('peer_copy_status'); } catch { return; }
    const ratio = state.total_bytes ? Math.min(1, state.done_bytes / state.total_bytes) : 0;
    $('peer-bar').style.width = `${Math.round(ratio * 100)}%`;
    const errors = (state.errors || []).length;
    $('peer-status').textContent = state.running
      ? t('peer.copying', { done: state.done_files, total: state.total_files })
      : errors
        ? t('peer.failed', { errors })
        : t('peer.copied', { files: state.done_files });
    if (state.running) { setTimeout(tick, 1500); return; }
    peerCopying = false;
    // The reasons, not just the count: a failed copy is only fixable when you can
    // read why.
    const list = $('peer-errors');
    list.replaceChildren();
    for (const message of (state.errors || []).slice(0, 10)) {
      list.append(element('li', '', message));
    }
    const rest = (state.errors || []).length - 10;
    if (rest > 0) list.append(element('li', '', t('peer.more_errors', { count: rest })));
    // The folder changed: re-inspect it exactly the way a finished download does,
    // so the page reflects what is now there and Start unlocks when the files are
    // in. A finished copy leaves nothing to download, and the offer says so.
    await inspect().catch(() => askOffer());
  };
  tick();
}

// While the models page is open, keep the peer list fresh; the first scan also
// starts the presence beacon.
setInterval(() => { if (!$('page-models').hidden && !peerCopying) peerScan(); }, 5000);

// ---- downloading the model files ----

let offer = null;           // what the hub would send for the current choices
let asked = 0;              // the latest question to the hub; earlier answers are dropped
let downloading = false;
let failure = null;         // why the last download ended, shown until something is changed

const downloadRequest = () => ({
  path: $('models').value.trim(),
  precision: onboarding.recommended && !mlx() ? formChoices().precision : null,
  source: radio('source') || 'auto',
  token: $('token').value.trim() || null,
});

// Sizes as people read them: megabytes until there is a gigabyte.
const amount = (bytes) => (bytes < 2 ** 30 ? `${Math.round(bytes / 2 ** 20)} MiB` : `${gib(bytes).toFixed(2)} GiB`);

// A failure is {kind, message} from the native side, or anything else as text.
function showOffer(error = failure) {
  const size = (bytes) => `${gib(bytes).toFixed(1)} GiB`;
  const kind = error?.kind || (error ? 'other' : null);
  const hubName = (error?.source || radio('source')) === 'modelscope' ? t('download.modelscope') : 'Hugging Face';
  $('download-error').hidden = !error;
  $('download-error-text').textContent = error ? t(`download.error.${kind}`, { hub: hubName }) : '';
  $('download-error-detail').textContent = error ? (error.message ?? String(error)) : '';
  // A private repository needs a token: it can be typed here.
  if (kind === 'private' || kind === 'forbidden') {
    $('token-row').hidden = false;
    if (kind === 'private') $('token').focus();
  }
  $('download').disabled = !offer || offer.remaining_bytes === 0;
  if (!offer) {
    $('download-size').textContent = '';
    $('download-text').textContent = error ? t('download.unavailable') : t('download.asking');
    return;
  }
  setRadio('source', offer.source);
  $('download-size').textContent = size(offer.bytes);
  $('download-text').textContent = offer.remaining_bytes === 0
    ? t('download.complete', { path: offer.path })
    : t(offer.remaining_bytes < offer.bytes ? 'download.partly' : 'download.offer',
      { folders: offer.folders.join(t('separator')), path: offer.path, remaining: size(offer.remaining_bytes) });
}

async function askOffer() {
  if (downloading) return;
  const question = ++asked;
  $('download-card').hidden = false;
  offer = null;
  showOffer();
  try {
    const answer = await invoke('models_offer', { request: downloadRequest() });
    if (question !== asked) return;
    offer = answer;
    showOffer();
  } catch (error) {
    if (question === asked) showOffer(error);
  }
}

function showDownloading(on) {
  downloading = on;
  $('download-choices').hidden = on;
  $('download-progress').hidden = !on;
  ['models', 'browse'].forEach((id) => { $(id).disabled = on; });
  if (on) $('begin').disabled = true;
}

let marks = [];             // (time, bytes) of the last polls, for the rate

function downloadMessage(progress) {
  if (!progress.bytes) return t('download.connecting');
  const now = Date.now();
  marks.push([now, progress.bytes_done]);
  if (marks.length > 12) marks.shift();
  const [then, before] = marks[0];
  const rate = now > then ? ((progress.bytes_done - before) * 1000) / (now - then) : 0;
  const values = {
    percent: ((100 * progress.bytes_done) / progress.bytes).toFixed(1),
    done: amount(progress.bytes_done), total: amount(progress.bytes),
    rate: `${(rate / 2 ** 20).toFixed(1)} MiB/s`, file: progress.file, retries: progress.retries,
  };
  if (progress.retries) return t('download.retrying', values);
  return t(progress.checking ? 'download.checking' : 'download.progress', values);
}

async function followDownload() {
  const status = await invoke('download_status');
  const { progress } = status;
  if (status.running) {
    $('download-bar').style.width = `${progress.bytes ? (100 * progress.bytes_done) / progress.bytes : 0}%`;
    $('download-message').textContent = downloadMessage(progress);
    setTimeout(() => followDownload().catch((error) => { showDownloading(false); showOffer(error); }), 500);
    return;
  }
  showDownloading(false);
  if (status.path && !$('models').value.trim()) $('models').value = status.path;
  await inspect();
  failure = status.error || null;
  showOffer();
}

$('download').addEventListener('click', async () => {
  // Downloading into the default folder makes it the chosen one.
  if (!$('models').value.trim() && offer) $('models').value = offer.path;
  const request = downloadRequest();
  showDownloading(true);
  $('download-bar').style.width = '0%';
  $('download-message').textContent = t('download.connecting');
  $('download-error').hidden = true;
  marks = [];
  failure = null;
  try {
    await invoke('download_models', { request });
    await followDownload();
  } catch (error) {
    showDownloading(false);
    showOffer(error);
  }
});
$('download-stop').addEventListener('click', () => invoke('stop_download'));
const changed = () => { failure = null; askOffer(); };
document.querySelectorAll('input[name="source"]').forEach((input) => input.addEventListener('change', changed));
$('token').addEventListener('change', changed);

async function showWizard() {
  onboarding = await invoke('onboarding_state');
  reached = 0;
  $('models').value = onboarding.settings.models || onboarding.default_models || '';
  $('choice-precision').hidden = mlx();
  $('choice-memory').hidden = mlx();
  fillPrecisions();
  if (onboarding.recommended) {
    const saved = onboarding.settings.launch;
    // Saved manual choices are laid over the recommendation, as the service does.
    fillForm(saved?.mode === 'manual'
      ? choicesOf({ ...onboarding.recommended, ...saved })
      : choicesOf(onboarding.recommended));
    $('choices').hidden = sameChoices(formChoices(), choicesOf(onboarding.recommended));
    $('adjust').hidden = !$('choices').hidden;
  }
  showHardware();
  showPlan();
  go('computer');
  await inspect();
  // A download started before the page was reopened is followed again.
  if ((await invoke('download_status')).running) {
    showDownloading(true);
    await followDownload();
  }
}

function launchChoices() {
  if (!onboarding.recommended) return { mode: 'auto' };
  const chosen = formChoices();
  return sameChoices(chosen, choicesOf(onboarding.recommended)) ? { mode: 'auto' } : { mode: 'manual', ...chosen };
}

document.querySelectorAll('[data-go]').forEach((button) =>
  button.addEventListener('click', () => go(button.dataset.go)));
document.querySelectorAll('#steps button').forEach((button) =>
  button.addEventListener('click', () => go(button.parentElement.dataset.step)));
$('adjust').addEventListener('click', () => { $('choices').hidden = false; $('adjust').hidden = true; });
$('reset').addEventListener('click', () => { fillForm(choicesOf(onboarding.recommended)); showPlan(); inspect(); });
$('choices').addEventListener('change', () => { showPlan(); inspect(); });
$('models').addEventListener('change', inspect);
$('browse').addEventListener('click', async () => {
  const folder = await invoke('pick_folder');
  if (folder) {
    $('models').value = folder;
    await inspect();
  }
});
$('begin').addEventListener('click', async () => {
  // The folder may have changed since the last look — never start on stale facts.
  // The re-inspection re-enables or disables the button; only a still-ready
  // folder commits the setup.
  try { await inspect(); } catch { /* keep the last known state */ }
  if ($('begin').disabled) return;
  // Client-only setup commits without a models folder; the node carries the choice.
  begin('apply_setup', {
    models: clientChoice ? null : $('models').value.trim() || null,
    launch: launchChoices(),
    client: clientChoice,
  });
});
$('retry').addEventListener('click', () => begin('begin_setup'));
$('change').addEventListener('click', () => showWizard().catch((error) => showError(String(error))));

// The steps are shown the first time, and whenever the menu asks for them ("#setup").
// Afterwards, and when a service is already running, the page goes straight to it.
applyLanguage();
(async () => {
  try {
    const state = await invoke('onboarding_state');
    const saved = state.settings.language;
    if (Object.hasOwn(STRINGS, saved ?? '') && saved !== language) setLanguage(saved);
    if (location.hash === '#setup' || (!state.running && !state.settings.onboarded)) {
      await showWizard();
    } else {
      reached = STEPS.length - 1;
      await begin('begin_setup');
    }
  } catch (error) {
    showError(String(error));
  }
})();
