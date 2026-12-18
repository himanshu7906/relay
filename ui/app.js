const byId = (id) => document.getElementById(id);
const appearance = byId('appearance');
const systemTheme = window.matchMedia('(prefers-color-scheme: dark)');
let themePreference = 'system';
try { themePreference = localStorage.getItem('relay-appearance') || 'system'; } catch {}
if (!['system', 'light', 'dark'].includes(themePreference)) themePreference = 'system';
function applyAppearance() {
  document.documentElement.dataset.theme = themePreference === 'system'
    ? (systemTheme.matches ? 'dark' : 'light') : themePreference;
  appearance.value = themePreference;
}
appearance.addEventListener('change', () => {
  themePreference = appearance.value;
  try { localStorage.setItem('relay-appearance', themePreference); } catch {}
  applyAppearance();
});
systemTheme.addEventListener('change', applyAppearance);
applyAppearance();
const initialFile = new URLSearchParams(location.search).get('file');
const welcomeScreen = new URLSearchParams(location.search).get('welcome') === '1';
const incoming = location.hash.slice(1);
if (/^[a-f0-9]{64}$/.test(incoming)) {
  sessionStorage.setItem('relay-key', incoming);
  history.replaceState(null, '', location.pathname);
}
const key = sessionStorage.getItem('relay-key');
let state;
let note;
let loadingNote = 0;
let displayedNote = '';
let signature = '';
let pending = false;
let observed = '';
let runningPoll = false;
let queueFocus = '';
let providerSettings = '';
let activeView = 'workspace';
let fileGeneration = 0;
let fileSearchTimer;
let treeRequest;
let treeBusy = false;
let treeInvoker;
let selectedFile = '';
let fileRead = 0;
let fileDocument;
let fileSaving = false;
let fileLineCount = 0;
const expandedFolders = new Set();
let selectedSession;
let displayedSession;
let submittingSession;
let refreshSequence = 0;
let tabSignature = '';
const drafts = new Map();
const taskInput = byId('task');
byId('resume-task').addEventListener('click', () => {
  if (!state?.current || state.busy) return;
  if (taskInput.value.trim() && !window.confirm('Replace the unsent draft with the interrupted task?')) return;
  taskInput.value = state.current.task;
  drafts.set(state.session, taskInput.value);
  resizeTaskInput();
  taskInput.focus();
});
function resizeTaskInput() {
  if (!taskInput.clientWidth) return;
  const previousScroll = taskInput.scrollTop;
  taskInput.style.height = '38px';
  const next = `${Math.max(38, taskInput.scrollHeight)}px`;
  taskInput.style.height = next;
  taskInput.scrollTop = taskInput.selectionEnd === taskInput.value.length
    ? taskInput.scrollHeight : previousScroll;
}
let taskWidth = 0;
new ResizeObserver(() => {
  if (taskInput.clientWidth !== taskWidth) {
    taskWidth = taskInput.clientWidth;
    resizeTaskInput();
  }
}).observe(taskInput);
const desktop = window.__RELAY_DESKTOP__ === true;

const labels = {
  running: 'Agent working', answered: 'Agent responded', failed: 'Run failed',
  limited: 'Provider limit reached', stopped: 'Stop requested', interrupted: 'Run interrupted',
};
const text = (id, value) => {
  const el = byId(id);
  if (el.textContent !== value) el.textContent = value;
};

async function request(path, method = 'GET', body) {
  const response = await fetch(path, {
    method, headers: { 'X-Relay-Key': key || '', ...(body ? { 'Content-Type': 'application/json' } : {}) },
    body: body ? JSON.stringify(body) : undefined,
  });
  const type = response.headers.get('content-type') || '';
  if (!type.includes('application/json')) {
    throw new Error(response.ok ? 'Relay returned an unexpected response.' : (await response.text()).slice(0, 400));
  }
  const result = await response.json();
  if (!response.ok) throw new Error(result.error || `Request failed (HTTP ${response.status}).`);
  return result;
}

function showError(message = '') {
  text('error', message);
  byId('error').hidden = !message;
}

function agentName(id) { return state.providers.find((provider) => provider.id === id)?.name || id; }
function providerModel(config, id) { return config.models?.[id] ?? (id === 'ollama' ? config.model : ''); }
function accountReady(provider, config) {
  const name = provider.firstAccount ?? config.accounts?.[provider.id];
  return !name || provider.accountProfiles?.some((entry) => entry.name === name && entry.ready);
}
function providerLabel(agent, account) { return account ? `${agentName(agent)} · ${account}` : agentName(agent); }
function dirty() { return note && note.value !== byId('note-text').value; }
function updateSave() { byId('save').disabled = Boolean(state?.busy || pending || !note || !dirty() || note.clipped || note.readOnly); }

function element(tag, value, className) {
  const node = document.createElement(tag);
  if (value) node.textContent = value;
  if (className) node.className = className;
  return node;
}

function button(value, label, action, disabled = false) {
  const node = element('button', value);
  node.type = 'button';
  if (label) node.setAttribute('aria-label', label);
  node.disabled = disabled;
  node.addEventListener('click', action);
  return node;
}

// Render a deliberately small Markdown subset using text nodes.
function renderResponse(container, value) {
  if (container.dataset.source === value) return;
  container.dataset.source = value;
  container.replaceChildren();
  let block = null;
  let paragraph = [];
  const flush = () => {
    if (paragraph.length) container.append(element('p', paragraph.join('\n')));
    paragraph = [];
  };
  for (const line of value.split('\n')) {
    if (line.startsWith('```')) {
      if (block) {
        container.append(element('pre', block.join('\n'), 'response-code'));
        block = null;
      } else {
        flush();
        block = [];
        const language = line.slice(3).trim();
        if (language) container.append(element('div', language, 'code-language'));
      }
    } else if (block) block.push(line);
    else if (!line.trim()) flush();
    else if (/^#{1,6} /.test(line)) {
      flush();
      container.append(element('h3', line.replace(/^#+ /, '')));
    } else paragraph.push(line);
  }
  flush();
  if (block) container.append(element('pre', block.join('\n'), 'response-code'));
}

function accountRoutingControls(provider, config, blocked) {
  const id = provider.id;
  const saved = config.accountRouting?.[id] || {};
  const installed = new Map(provider.accountProfiles.map((item) => [item.name, item]));
  const priority = [...(saved.priority || [])];
  for (const name of installed.keys()) {
    if (!priority.some((item) => item.name === name)) priority.push({ name, eligible: false });
  }
  const save = (partial, focus) => {
    queueFocus = focus;
    void saveSettings({ accountRouting: { ...config.accountRouting, [id]: { ...saved, priority, ...partial } } });
  };
  const details = element('div', '', 'account-routing');
  function setting(key, title, disabled) {
    const label = element('label', '', 'account-check');
    const check = element('input');
    check.id = `account-routing-${id}-${key}`;
    check.type = 'checkbox';
    check.checked = Boolean(saved[key]);
    check.disabled = blocked || disabled;
    check.onchange = () => save({ [key]: check.checked }, check.id);
    label.append(check, element('span', title));
    return label;
  }
  details.append(
    setting('automatic', 'Switch accounts on usage limits', false),
    setting('startWithPriority', 'Start with the first ready account below', !saved.automatic),
    element('p', 'Checked accounts are tried from top to bottom.', 'helper'),
  );
  if (!priority.length) {
    details.append(element('p', 'Add account profiles above to set up fallback.', 'helper'));
    return details;
  }
  const list = element('ol', '', 'account-priority');
  list.setAttribute('aria-label', `${provider.name} account priority`);
  for (const [index, item] of priority.entries()) {
    const profile = installed.get(item.name);
    const row = element('li');
    const label = element('label', '', 'account-check');
    const eligible = element('input');
    eligible.id = `eligible-${id}-${item.name}`;
    eligible.type = 'checkbox';
    eligible.checked = item.eligible;
    eligible.disabled = blocked;
    eligible.setAttribute('aria-label', `Allow automatic use of ${item.name}`);
    eligible.onchange = () => {
      const next = priority.map((entry) => entry.name === item.name ? { ...entry, eligible: eligible.checked } : entry);
      save({ priority: next }, eligible.id);
    };
    const signing = id === 'codex' && state.signIn?.name === item.name && state.signIn.status === 'running';
    const availability = signing ? ' · Signing in…' : profile?.ready ? ' · Ready' : profile ? ' · Setup required' : ' · Missing';
    label.append(eligible, element('span', item.name + availability));
    row.append(label);
    const buttons = element('span', '', 'account-order');
    for (const [delta, icon, direction] of [[-1, '↑', 'up'], [1, '↓', 'down']]) {
      const control = button(icon, `Move ${item.name} ${direction} in account priority`, () => {
        const next = [...priority];
        [next[index], next[index + delta]] = [next[index + delta], next[index]];
        save({ priority: next }, control.id);
      }, blocked || index + delta < 0 || index + delta >= priority.length);
      control.id = `account-order-${id}-${item.name}-${direction}`;
      buttons.append(control);
    }
    row.append(buttons);
    if (profile && !profile.ready) {
      if (desktop && id === 'codex' && provider.detected) {
        row.append(button('Sign in', `Sign in to Codex as ${item.name}`, () => signInToCodex(item.name),
          blocked || state.signIn?.status === 'running'));
      } else {
        const setup = element('details', '', 'account-help');
        setup.append(element('summary', `Set up ${item.name}`), element('p', profile.setup, 'helper'));
        row.append(setup);
      }
    }
    if (profile) {
      const signIn = id === 'codex' && state.signIn?.name === item.name && state.signIn.status === 'running';
      const remove = button('Remove', `Remove ${provider.name} account ${item.name}`,
        () => openRemoveAccount(provider, item.name), blocked || signIn);
      remove.className = 'remove-account';
      row.append(remove);
    }
    list.append(row);
  }
  details.append(list);
  return details;
}

function renderQueue() {
  const { config, busy, current } = state;
  const blocked = busy || pending;
  const canResume = ['failed', 'stopped', 'limited', 'interrupted'].includes(current?.status) && Boolean(current.task);
  const nextSignature = JSON.stringify([config, blocked, canResume && current.task, state.session, state.providers, state.signIn, providerSettings]);
  if (signature === nextSignature) return;
  signature = nextSignature;
  const focused = queueFocus || document.activeElement?.id;
  const list = byId('agents');
  const other = byId('undetected-agents');
  list.replaceChildren();
  other.replaceChildren();
  const detected = state.providers.filter((item) => item.detected).length;
  text('agent-count', detected ? `${detected} found on this device. Move agents to set their run order.` : 'No agent CLIs found. Install one, then scan again.');
  byId('scan-agents').disabled = blocked;
  const isInQueue = (id) => config.enabled.includes(id) || state.providers.some((item) => item.id === id && (item.detected || item.available));
  const visibleOrder = config.order.filter(isInQueue);
  for (const [index, id] of config.order.entries()) {
    const provider = state.providers.find((item) => item.id === id);
    const enabled = config.enabled.includes(id);
    const row = element('li', '', 'agent');
    const main = element('div', '', 'provider-main');
    const label = element('label');
    const check = element('input');
    check.id = `enable-${id}`;
    check.type = 'checkbox';
    check.checked = enabled;
    check.disabled = blocked || !provider.available;
    check.setAttribute('aria-label', `Enable ${provider.name}`);
    check.onchange = () => {
      const next = check.checked ? [...config.enabled, id] : config.enabled.filter((item) => item !== id);
      const selected = config.order.find((item) => next.includes(item) && state.providers.some((candidate) => candidate.id === item && candidate.available)) || config.selected;
      queueFocus = check.id;
      void saveSettings({ enabled: next, selected });
    };
    label.append(check);
    label.append(element('strong', provider.name));
    main.append(label);
    const meta = element('div', '', 'provider-meta');
    const availability = enabled && config.selected === id ? 'Runs first'
      : provider.available ? enabled ? 'Enabled' : 'Available' : id === 'ollama' ? 'Set a model' : 'CLI missing';
    meta.append(element('span', availability, 'mono'));
    const arrows = element('div');
    for (const [shift, glyph, direction] of [[-1, '↑', 'up'], [1, '↓', 'down']]) {
      const neighbor = visibleOrder[visibleOrder.indexOf(id) + shift];
      const move = button(glyph, `Move ${provider.name} ${direction}`, () => {
        const order = [...config.order];
        const otherIndex = order.indexOf(neighbor);
        [order[index], order[otherIndex]] = [order[otherIndex], order[index]];
        queueFocus = `move-${id}-${direction}`;
        const first = order.find((item) => config.enabled.includes(item) && state.providers.some((provider) => provider.id === item && provider.available));
        void saveSettings({ order, selected: first || config.selected });
      }, blocked || !isInQueue(id) || !neighbor);
      move.id = `move-${id}-${direction}`;
      arrows.append(move);
    }
    meta.append(arrows);
    const show = button(providerSettings === id ? 'Hide settings' : 'Settings', `${provider.name} settings`, () => {
      providerSettings = providerSettings === id ? '' : id;
      queueFocus = show.id;
      renderQueue();
    });
    show.id = `settings-${id}`;
    show.setAttribute('aria-expanded', String(providerSettings === id));
    show.setAttribute('aria-controls', `provider-panel-${id}`);
    meta.append(show);
    row.append(main, meta);
    const panel = element('section', '', 'provider-panel');
    panel.id = `provider-panel-${id}`;
    panel.hidden = providerSettings !== id;
    row.append(panel);
    if (canResume && provider.available && enabled && accountReady(provider, config)) {
      panel.append(button('Resume here', `Resume with ${provider.name}`, () => submitRun(id, current.task), blocked));
    }
    const modelForm = element('form', '', 'provider-model');
    const modelLabel = element('label', 'Model');
    const model = element('input');
    modelLabel.htmlFor = model.id = `model-${id}`;
    model.setAttribute('aria-label', `${provider.name} model`);
    model.type = 'text';
    model.maxLength = 128;
    model.autocomplete = 'off';
    model.disabled = blocked;
    model.placeholder = id === 'ollama' ? 'Installed model name' : 'Provider default';
    model.value = providerModel(config, id);
    const apply = element('button', 'Set model');
    apply.type = 'submit';
    apply.disabled = blocked;
    modelForm.append(modelLabel, model, apply);
    const browse = button('Browse models', `Browse ${provider.name} models`, () => openModels(provider), blocked);
    browse.id = `browse-models-${id}`;
    modelForm.append(browse);
    if (id !== 'ollama') {
      const useDefault = button('Use default', `Use provider default for ${provider.name}`, () => {
        model.value = '';
        modelForm.requestSubmit(apply);
      }, blocked);
      modelForm.append(useDefault);
    }
    modelForm.onsubmit = (event) => {
      event.preventDefault();
      queueFocus = model.id;
      void saveSettings({ models: { ...config.models, [id]: model.value.trim() } });
    };
    panel.append(modelForm);
    if (provider.supportsAccounts) {
      const profileRow = element('div', '', 'provider-model');
      const profileLabel = element('label', 'Starting account');
      const profiles = element('select');
      profileLabel.htmlFor = profiles.id = `account-${id}`;
      profiles.setAttribute('aria-label', `${provider.name} account`);
      const currentName = config.accounts?.[id] || '';
      for (const entry of [{name:'', ready:true}, ...provider.accountProfiles]) {
        const option = element('option', entry.name ? entry.name + (entry.ready ? '' : ' (setup required)') : 'CLI default');
        option.value = entry.name;
        profiles.append(option);
      }
      const selected = provider.accountProfiles.find((entry) => entry.name === currentName);
      if (currentName && !selected) {
        const missing = element('option', `${currentName} (missing)`);
        missing.value = currentName;
        profiles.append(missing);
      }
      profiles.value = currentName;
      profiles.disabled = blocked;
      profiles.onchange = () => {
        queueFocus = profiles.id;
        void saveSettings({ accounts: { ...config.accounts, [id]: profiles.value } });
      };
      profileRow.append(profileLabel, profiles, button('Add account', `Add ${provider.name} account profile`, () => openAccountDialog(provider), blocked));
      if (currentName && !selected) profileRow.append(element('p', 'Select a different account or add this one on this device.', 'helper account-setup'));
      panel.append(profileRow, accountRoutingControls(provider, config, blocked));
      if (id === 'codex' && provider.accountProfiles.some((item) => item.name === state.signIn?.name)) {
        const status = state.signIn;
        const message = status.status === 'running' ? `Finish signing in to ${status.name} in your browser.` :
          status.status === 'complete' ? `${status.name} is signed in.` : `Sign-in for ${status.name} did not finish. Try again from the account list.`;
        const notice = element('p', message, 'helper');
        notice.setAttribute('role', 'status');
        panel.append(notice);
      }
    }
    (isInQueue(id) ? list : other).append(row);
  }
  byId('other-agents').hidden = !other.childElementCount;
  const fallback = byId('fallback');
  fallback.checked = config.fallback;
  fallback.disabled = blocked;
  if (!blocked && focused && document.activeElement === document.body) {
    const target = byId(focused);
    if (target && !target.disabled) target.focus();
    else if (focused.startsWith('move-') || focused.startsWith('account-order-')) byId(focused.replace(/-(up|down)$/, (_, side) => side === 'up' ? '-down' : '-up'))?.focus();
  }
  if (!blocked) queueFocus = '';
}

function renderTabs() {
  const tabs = byId('session-tabs');
  const signature = JSON.stringify([state.sessions, state.session, state.activeSession]);
  if (tabSignature === signature) return;
  tabSignature = signature;
  const focused = document.activeElement?.id;
  tabs.replaceChildren(...state.sessions.map((session) => {
    const selected = session.id === state.session;
    const running = session.id === state.activeSession;
    const row = element('div', '', `session-tab${running ? ' is-running' : ''}`);
    const open = button(session.title, running ? `${session.title}, running` : '', () => void changeSession(session.id));
    open.id = `session-${session.id}`;
    open.title = session.title;
    open.role = 'tab';
    open.tabIndex = selected ? 0 : -1;
    open.setAttribute('aria-selected', String(selected));
    open.setAttribute('aria-controls', 'workspace-panel');
    const close = button('×', `Close session ${session.title}`, () => void closeSession(session.id), running);
    close.id = `close-session-${session.id}`;
    close.className = 'session-close';
    row.append(open, close);
    return row;
  }));
  if (focused?.includes('session-')) byId(focused)?.focus({preventScroll:true});
  byId(`session-${state.session}`)?.scrollIntoView({block:'nearest',inline:'nearest'});
}

function renderRun() {
  const { current, activity, started, finished, turns } = state;
  const running = state.activeSession === state.session;
  const submitting = submittingSession === state.session;
  byId('run-indicator').hidden = !running && !submitting;
  text('run-status', submitting && !running ? 'Submitting prompt…' :
    running ? 'Task running' : labels[current?.status] || 'Ready');
  if (started) {
    const seconds = Math.max(0, Math.floor(((finished || Date.now()) - started) / 1000));
    text('run-elapsed', `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, '0')}`);
  } else text('run-elapsed', '');
  byId('activity-panel').hidden = !activity.length && !submitting;
  const last = activity.at(-1);
  text('activity-latest', last ? `${last.agent ? agentName(last.agent) + ' · ' : ''}${last.label}` : 'Sending your prompt…');
  const list = byId('activity-events');
  if (list.dataset.signature !== JSON.stringify(activity)) {
    const follow = list.scrollTop + list.clientHeight >= list.scrollHeight - 28;
    list.dataset.signature = JSON.stringify(activity);
    list.replaceChildren(...activity.map((entry) => {
      const row = element('li');
      const stamp = new Date(entry.at);
      const time = element('time', stamp.toLocaleTimeString([], {hour:'2-digit',minute:'2-digit',second:'2-digit'}));
      time.dateTime = stamp.toISOString();
      row.append(time, element('span', `${entry.agent ? agentName(entry.agent) + ' · ' : ''}${entry.label}`));
      return row;
    }));
    if (follow) list.scrollTop = list.scrollHeight;
  }
  byId('past-turns').hidden = !turns.length;
  const previous = byId('turn-list');
  const signature = JSON.stringify(turns);
  if (previous.dataset.signature !== signature) {
    previous.dataset.signature = signature;
    previous.replaceChildren(...turns.map((turn) => {
      const item = element('div', '', 'history-turn');
      const prompt = element('article', '', 'message user-message');
      prompt.append(element('h2', 'You'), element('p', turn.task));
      item.append(prompt);
      const answer = element('article', '', 'message agent-message');
      answer.append(element('h2', agentName(turn.agent)));
      if (turn.response) {
        const body = element('div', '', 'response rendered-response');
        renderResponse(body, turn.response);
        answer.append(body);
      }
      if (turn.detail) answer.append(element('p', turn.detail, 'detail'));
      if (!turn.response && !turn.detail) answer.append(element('p', labels[turn.status] || turn.status, 'helper'));
      item.append(answer);
      return item;
    }));
  }
}

function render() {
  const timeline = byId('workspace-panel').querySelector('.timeline');
  const follow = timeline.dataset.session !== String(state.session) ||
    timeline.scrollHeight - timeline.scrollTop - timeline.clientHeight < 48;
  timeline.dataset.session = String(state.session);
  const { config, current, busy, git, memory } = state;
  const selected = state.providers.find((provider) => provider.id === config.selected);
  text('project', state.project);
  byId('project').title = state.root;
  text('branch', !state.gitEnabled ? 'Local folder' : git ? `${git.branch} @ ${git.head}` : state.gitNotice ? 'Git status unavailable' : 'Checking Git status…');
  text('sidebar-project', state.project);
  byId('sidebar-project').title = state.root;
  text('connection', desktop ? 'Desktop session' : 'Local session');
  text('run-owner', current ? providerLabel(current.agent, current.account) : 'Providers');
  const running = state.activeSession === state.session;
  const submitting = submittingSession === state.session;
  byId('run-status').dataset.tone = running || submitting ? 'running' : ['limited', 'failed', 'stopped', 'interrupted'].includes(current?.status) ? 'warn' : 'ready';
  text('work-subtitle', busy && !running ? 'Another session is running. You can prepare a task in this tab.' :
    current?.model ? `Model · ${current.model}` : 'Run and resume work across providers.');
  text('detail', current?.detail || '');
  byId('detail').hidden = !current?.detail;
  text('current-task', current?.task || '');
  byId('current-prompt').hidden = !current?.task;
  byId('empty').hidden = Boolean(current) || submitting;
  renderResponse(byId('response'), current?.response || '');
  byId('resume-task').hidden = busy || !['interrupted', 'limited', 'stopped', 'failed'].includes(current?.status);
  byId('agent-message').hidden = !current?.response;
  byId('review-changes').hidden = !git?.changes;
  const attempted = current?.attempts || [];
  if (byId('attempts').dataset.signature !== JSON.stringify(attempted)) {
    byId('attempts').dataset.signature = JSON.stringify(attempted);
    byId('attempts').replaceChildren(...attempted.map(({ agent, outcome, account }) => element('li', `${providerLabel(agent, account)} · ${({ quota: 'limit', ok: 'responded', error: 'failed' })[outcome]}`)));
  }
  const model = providerModel(config, selected.id);
  const selectedReady = accountReady(selected, config);
  const chooser = byId('quick-agent');
  const options = state.providers.filter(provider => config.enabled.includes(provider.id) || provider.id === config.selected);
  const choices = JSON.stringify(options.map(provider => [provider.id, provider.name, provider.available]));
  if (chooser.dataset.signature !== choices) {
    chooser.dataset.signature = choices;
    chooser.replaceChildren(...options.map(provider => {
      const option = element('option', provider.name);
      option.value = provider.id;
      option.disabled = !provider.available;
      return option;
    }));
  }
  chooser.value = config.selected;
  chooser.disabled = busy || pending;
  text('quick-model', model || 'Default model');
  byId('quick-model').disabled = busy || pending || !selected.available;
  text('target', !selectedReady ? 'Set up the selected account in Providers & routing' : config.enabled.includes(selected.id) && selected.available ? `With ${providerLabel(selected.id, selected.firstAccount ?? config.accounts?.[selected.id])}${model ? ` · ${model}` : ' · Provider default'}` : 'Enable and select an agent');
  byId('run').disabled = busy || pending || !config.enabled.includes(selected.id) || !selected.available || !selectedReady;
  byId('stop').hidden = !running;
  if (taskInput.readOnly !== submitting) taskInput.readOnly = submitting;
  text('git', git ? (git.changes ? git.changes + (git.clipped ? '\n[Excerpt clipped]' : '') : 'No working-tree changes.') : '');
  byId('git').hidden = !git;
  text('git-count', git ? (git.clipped ? 'Excerpt' : git.changes ? String(git.changes.split('\n').length) : 'Clean') : '—');
  const gitNotice = !state.gitEnabled ? 'Git status is available when you open a Git repository root with Git installed.' :
    state.gitNotice ? `Git refresh paused. ${state.gitNotice}${git ? ' Showing the last working-tree snapshot.' : ''}` :
    git ? '' : 'Reading the Git working tree…';
  text('git-notice', gitNotice);
  byId('git-notice').hidden = !gitNotice;
  text('memory-count', `${memory.archived} archived`);
  text('memory-session-count', String((memory.sessionTurns || 0) + Number(Boolean(current))));
  text('memory-active-count', String(memory.active));
  text('memory-archive-count', String(memory.archived));
  text('context-summary', `Memory · ${memory.active} active`);
  const route = config.order.slice(config.order.indexOf(config.selected)).filter(id => config.enabled.includes(id) && state.providers.some(provider => provider.id === id && provider.available));
  const routeLabel = (config.fallback ? route : route.slice(0, 1)).map(agentName).join(' → ');
  text('routing-preview', routeLabel || 'Enable an installed agent to set the route.');
  text('route-summary', config.fallback ? `Handoff on limits${routeLabel ? ` · ${routeLabel}` : ''}` : 'Manual handoff');
  text('memory-status', memory.error ? `Compaction paused. ${memory.error}` : `${memory.active} recent · ${memory.archived} archived`);
  text('fallback-status', config.fallback ? 'Automatic fallback enabled' : 'Manual handoff');
  renderQueue();
  renderTabs();
  renderRun();
  if (follow) timeline.scrollTop = timeline.scrollHeight;
  updateSave();
  updateFileSave();
}

async function refresh() {
  const serial = ++refreshSequence;
  const requested = selectedSession;
  const next = await request(requested ? `/api/state?session=${requested}` : '/api/state');
  if (serial !== refreshSequence || requested !== selectedSession) return;
  const agentFinished = state?.busy && !next.busy;
  state = next;
  selectedSession = state.session;
  if (displayedSession !== state.session) {
    byId('task').value = drafts.get(state.session) ?? '';
    resizeTaskInput();
    displayedSession = state.session;
  }
  const now = `${state.session}/${state.current?.status}/${state.current?.agent}/${JSON.stringify(state.current?.attempts)}`;
  if (observed && now !== observed && !state.busy) {
    if (!dirty() && ['RELAY.md', 'JOURNAL.md'].includes(byId('note').value)) await loadNote();
  }
  if (agentFinished) void loadFiles();
  observed = now;
  render();
}

async function transact(operation) {
  if (!state || pending) return;
  pending = true;
  showError();
  render();
  try { await operation(); await refresh(); } catch (error) { showError(error.message); }
  finally { pending = false; render(); }
}

const saveSettings = (partial) => transact(async () => {
  state.config = await request('/api/settings', 'PUT', { ...state.config, ...partial });
});

let accountProvider;
let removeProfile;
let catalogProvider;
let catalogRequest = 0;

function openRemoveAccount(provider, name) {
  removeProfile = {agent: provider.id, name};
  text('remove-account-title', `Remove ${name}?`);
  text('remove-account-detail', `${name} will disappear from Relay on this device. Its local profile will move to Relay’s recovery folder.`);
  text('remove-account-error', '');
  byId('remove-account-dialog').showModal();
  byId('remove-account-cancel').focus();
}

byId('remove-account-cancel').onclick = () => byId('remove-account-dialog').close();
byId('remove-account-dialog').addEventListener('cancel', (event) => {
  if (byId('remove-account-submit').disabled) event.preventDefault();
});
byId('remove-account-form').onsubmit = async (event) => {
  event.preventDefault();
  const submit = byId('remove-account-submit');
  const cancel = byId('remove-account-cancel');
  if (submit.disabled || !removeProfile) return;
  submit.disabled = cancel.disabled = true;
  text('remove-account-error', '');
  try {
    const result = await request('/api/profiles', 'DELETE', removeProfile);
    state.config = result.config;
    byId('remove-account-dialog').close();
    queueFocus = `account-${removeProfile.agent}`;
    await refresh();
  } catch (error) {
    if (byId('remove-account-dialog').open) text('remove-account-error', error.message);
    else showError(error.message);
  } finally {
    submit.disabled = cancel.disabled = false;
  }
};

function openModels(provider) {
  catalogProvider = provider;
  text('models-title', `${provider.name} models`);
  byId('models-dialog').showModal();
  void loadModels();
}

async function loadModels() {
  const generation = ++catalogRequest;
  const provider = catalogProvider;
  const list = byId('models-list');
  list.hidden = true;
  list.replaceChildren();
  byId('models-reload').disabled = byId('models-apply').disabled = true;
  text('models-status', 'Loading model list…');
  try {
    const result = await request(`/api/providers/${provider.id}/models`);
    if (generation !== catalogRequest) return;
    const scope = result.account ? ` · ${result.account}` : '';
    if (!result.models.length) {
      text('models-status', `${result.source}${scope} returned no models. You can enter a model ID in Settings.`);
      return;
    }
    for (const entry of result.models) {
      const option = element('option', entry.label && entry.label !== entry.id ? `${entry.label} · ${entry.id}` : entry.id);
      option.value = entry.id;
      list.append(option);
    }
    list.hidden = false;
    list.value = providerModel(state.config, provider.id);
    if (list.selectedIndex < 0) list.selectedIndex = 0;
    text('models-status', `${result.source}${scope}`);
    byId('models-apply').disabled = false;
    list.focus();
  } catch (error) {
    if (generation === catalogRequest) text('models-status', error.message);
  } finally {
    if (generation === catalogRequest) byId('models-reload').disabled = false;
  }
}

byId('models-close').onclick = () => byId('models-dialog').close();
byId('models-reload').onclick = () => void loadModels();
byId('models-dialog').addEventListener('close', () => {
  ++catalogRequest;
  if (catalogProvider) byId(`browse-models-${catalogProvider.id}`)?.focus();
});
byId('models-form').onsubmit = async (event) => {
  event.preventDefault();
  const button = byId('models-apply');
  const value = byId('models-list').value;
  if (button.disabled || !value) return;
  button.disabled = true;
  const agent = catalogProvider.id;
  try {
    state.config = await request('/api/settings', 'PUT', { ...state.config, models: { ...state.config.models, [agent]: value } });
    byId('models-dialog').close();
    await refresh();
  } catch (error) {
    text('models-status', error.message);
    button.disabled = false;
  }
};
function signInToCodex(name) {
  return transact(() => request('/api/profiles/sign-in', 'POST', { agent: 'codex', name }));
}

byId('scan-agents').onclick = () => transact(() => request('/api/providers/scan', 'POST'));

function openAccountDialog(provider) {
  accountProvider = provider.id;
  const signIn = desktop && provider.id === 'codex' && provider.detected;
  text('account-title', `Add ${provider.name} account`);
  text('account-intro', signIn ? 'Give this account a nickname, then finish signing in in your browser.' : 'Give this account a nickname. Relay will show its setup instructions.');
  text('account-submit', signIn ? 'Add and sign in' : 'Add account');
  text('account-error', '');
  byId('account-name').value = '';
  byId('account-dialog').showModal();
  byId('account-name').focus();
}
byId('account-cancel').onclick = () => byId('account-dialog').close();
byId('account-dialog').addEventListener('cancel', (event) => {
  if (byId('account-submit').disabled) event.preventDefault();
});
byId('account-form').onsubmit = async (event) => {
  event.preventDefault();
  const submit = byId('account-submit');
  if (submit.disabled) return;
  submit.disabled = byId('account-cancel').disabled = true;
  const agent = accountProvider;
  const name = byId('account-name').value;
  const canSignIn = desktop && agent === 'codex' && state.providers.find((provider) => provider.id === agent)?.detected;
  text('account-error', '');
  try {
    await request('/api/profiles', 'POST', { agent, name });
    byId('account-dialog').close();
    queueFocus = `account-${agent}`;
    await refresh();
    if (canSignIn) await signInToCodex(name);
  } catch (error) {
    if (byId('account-dialog').open) text('account-error', error.message);
    else showError(error.message);
  } finally {
    submit.disabled = byId('account-cancel').disabled = false;
  }
};
const submitRun = (agent, task) => {
  if (!state || pending) return;
  const session = state.session;
  return transact(async () => {
    submittingSession = session;
    render();
    try {
      await request('/api/run', 'POST', { agent, task, session });
      drafts.set(session, '');
      byId('task').value = '';
      resizeTaskInput();
      if (activeView !== 'files') openView('workspace');
    } finally { submittingSession = undefined; }
  });
};

async function changeSession(id) {
  if (!state || pending || selectedSession === id) { if (state?.session === id) openView('workspace'); return; }
  selectedSession = id;
  showError();
  try { await refresh(); openView('workspace'); }
  catch (error) { selectedSession = state.session; showError(error.message); }
}

function closeSession(id) {
  return transact(async () => {
    const result = await request(`/api/sessions/${id}`, 'DELETE');
    if (selectedSession === id) selectedSession = result.id;
  });
}

function openSession(reopen = false) {
  return transact(async () => {
    const result = await request(reopen ? '/api/sessions/reopen' : '/api/sessions', 'POST');
    selectedSession = result.id;
    openView('workspace');
    byId('task').focus();
  });
}

async function loadNote() {
  const name = byId('note').value;
  byId('global-help').hidden = name !== 'GLOBAL.md';
  const stamp = ++loadingNote;
  note = undefined;
  updateSave();
  byId('note-text').readOnly = true;
  text('note-status', 'Loading…');
  try {
    const result = await request(`/api/note?name=${encodeURIComponent(name)}`);
    if (stamp !== loadingNote) return;
    note = result;
    displayedNote = name;
    byId('note-text').value = note.value;
    byId('note-text').readOnly = Boolean(note.clipped || note.readOnly);
    text('note-status', note.readOnly ? 'Generated by Relay' : note.clipped ? 'Excerpt · edit on disk' : 'Loaded');
  } catch (error) {
    if (stamp !== loadingNote) return;
    byId('note-text').value = '';
    text('note-status', error.message);
  }
  updateSave();
}

byId('fallback').onchange = () => saveSettings({ fallback: byId('fallback').checked });
byId('quick-agent').onchange = () => saveSettings({ selected: byId('quick-agent').value });
byId('quick-model').onclick = () => openModels(state.providers.find(provider => provider.id === state.config.selected));
byId('task-form').onsubmit = (event) => { event.preventDefault(); void submitRun(state.config.selected, byId('task').value); };
byId('task').oninput = () => {
  if (displayedSession) drafts.set(displayedSession, taskInput.value);
  resizeTaskInput();
};
byId('stop').onclick = () => transact(() => request('/api/stop', 'POST', {}));
byId('note-text').oninput = () => { text('note-status', dirty() ? 'Unsaved changes' : 'Loaded'); updateSave(); };
byId('note').onchange = () => {
  if (dirty() && !window.confirm('Discard the unsaved edits to this context file?')) { byId('note').value = displayedNote; return; }
  void loadNote();
};
byId('reload').onclick = () => {
  if (!dirty() || window.confirm('Discard the unsaved edits and reload this file?')) void loadNote();
};
byId('save').onclick = () => transact(async () => {
  const name = displayedNote;
  const result = await request(`/api/note?name=${encodeURIComponent(name)}`, 'PUT', { value: byId('note-text').value, revision: note.revision });
  if (displayedNote === name && byId('note').value === name) {
    note = result;
    text('note-status', dirty() ? 'Unsaved changes' : 'Saved');
  }
});
byId('archive-form').onsubmit = async (event) => {
  event.preventDefault();
  const submit = event.currentTarget.querySelector('button');
  const results = byId('archive-results');
  submit.disabled = true;
  results.replaceChildren(element('p', 'Searching…', 'helper'));
  try {
    const query = byId('archive-query').value.trim();
    const matches = await request(`/api/history?q=${encodeURIComponent(query)}`);
    const status = element('p', matches.length ? `${matches.length} matching checkpoints` : 'No archived checkpoints matched on this branch.', 'helper');
    status.setAttribute('role', 'status');
    results.replaceChildren(status, ...matches.map((checkpoint) => element('pre', checkpoint)));
  } catch (error) {
    const status = element('p', error.message, 'detail');
    status.setAttribute('role', 'alert');
    results.replaceChildren(status);
  } finally { submit.disabled = false; }
};

function closeMenus(restoreFocus = false) {
  for (const menu of document.querySelectorAll('.menu[open]')) {
    const focused = menu.contains(document.activeElement);
    menu.open = false;
    if (restoreFocus && focused) menu.querySelector('summary').focus();
  }
}

let historyOffset = 0;
let historyRequest = 0;
let historySearch = '';
async function loadHistory(reset = true) {
  const generation = ++historyRequest;
  const session = byId('history-session').value;
  if (!session) return;
  if (reset) { historyOffset = 0; historySearch = byId('history-query').value.trim(); byId('history-results').replaceChildren(); }
  byId('history-more').disabled = true;
  text('history-status', 'Loading messages…');
  try {
    const query = encodeURIComponent(historySearch);
    const result = await request(`/api/sessions/history?session=${encodeURIComponent(session)}&q=${query}&offset=${historyOffset}`);
    if (generation !== historyRequest) return;
    for (const run of result.turns) {
      const item = element('article', '', 'history-result');
      const prompt = element('div', '', 'message user-message');
      prompt.append(element('h2', 'You'), element('p', run.task));
      const answer = element('div', '', 'message agent-message');
      answer.append(element('h2', `${agentName(run.agent)} · ${labels[run.status] || run.status}`));
      if (run.response) answer.append(element('pre', run.response, 'response'));
      if (run.detail) answer.append(element('p', run.detail, 'detail'));
      item.append(prompt, answer);
      byId('history-results').append(item);
    }
    historyOffset += result.turns.length;
    text('history-status', historyOffset ? `${historyOffset} matching turns` : 'No matching turns.');
    byId('history-more').hidden = !result.more;
  } catch (error) { if (generation === historyRequest) text('history-status', error.message); }
  finally { if (generation === historyRequest) byId('history-more').disabled = false; }
}

async function openHistory() {
  try {
    const sessions = await request('/api/sessions/catalog');
    const chooser = byId('history-session');
    chooser.replaceChildren(...sessions.map(session => {
      const option = element('option', `${session.title}${session.closed ? ' (closed)' : ''}`);
      option.value = String(session.id);
      return option;
    }));
    chooser.value = String(state.session);
    await loadHistory();
  } catch (error) { text('history-status', error.message); }
}
byId('history-form').onsubmit = event => { event.preventDefault(); void loadHistory(); };
byId('history-session').onchange = () => void loadHistory();
byId('history-more').onclick = () => void loadHistory(false);
byId('history-open').onclick = () => transact(async () => {
  const session = byId('history-session').value;
  const reopened = await request(`/api/sessions/reopen?session=${encodeURIComponent(session)}`, 'POST');
  selectedSession = reopened.id;
  openView('workspace');
});

let skillCatalog = [];
let editedSkill;
function editSkill(skill) {
  editedSkill = skill;
  byId('skill-form').hidden = false;
  byId('skill-name').value = skill?.name || '';
  byId('skill-name').readOnly = Boolean(skill);
  byId('skill-scope').value = skill?.scope || 'project';
  byId('skill-scope').disabled = Boolean(skill);
  byId('skill-content').value = skill?.content || '';
  byId('skill-enabled').checked = skill?.enabled ?? true;
  byId('skill-always').checked = skill?.always ?? false;
  byId('skill-name').focus();
}

async function loadSkills() {
  text('skills-status', 'Loading skills…');
  try {
    skillCatalog = await request('/api/skills');
    const list = byId('skills-list');
    list.replaceChildren();
    for (const [scope, title] of [['global', 'Global skills'], ['project', 'Project skills']]) {
      const section = element('section', '', 'skill-group');
      section.append(element('h2', title));
      const entries = skillCatalog.filter(skill => skill.scope === scope);
      if (!entries.length) section.append(element('p', 'No skills in this scope.', 'helper'));
      for (const skill of entries) {
        const row = element('div', '', 'skill-row');
        const label = element('div');
        label.append(element('strong', skill.name), element('p', skill.enabled ? (skill.always ? 'Always included' : 'Relevant tasks and /'+skill.name) : 'Disabled', 'helper'));
        const controls = element('div', '', 'field-row');
        controls.append(button(skill.enabled ? 'Disable' : 'Enable', `${skill.enabled ? 'Disable' : 'Enable'} ${skill.name}`, async () => {
          try { await request('/api/skills', 'PUT', {...skill, enabled: !skill.enabled}); await loadSkills(); }
          catch (error) { text('skills-status', error.message); }
        }), button('Edit', `Edit ${skill.name}`, () => editSkill(skill)), button('Remove', `Remove ${skill.name}`, async () => {
          if (!window.confirm(`Remove ${skill.name} from ${scope} skills?`)) return;
          try { await request('/api/skills', 'DELETE', {scope, name: skill.name}); byId('skill-form').hidden = true; await loadSkills(); }
          catch (error) { text('skills-status', error.message); }
        }));
        row.append(label, controls);
        section.append(row);
      }
      list.append(section);
    }
    text('skills-status', `${skillCatalog.length} saved skills`);
  } catch (error) { text('skills-status', error.message); }
}

byId('skill-new').onclick = () => editSkill();
byId('skill-cancel').onclick = () => { byId('skill-form').hidden = true; };
byId('skill-import').onchange = async event => {
  const file = event.target.files?.[0];
  event.target.value = '';
  if (!file) return;
  if (file.size > 32768) { text('skills-status', 'Select a Markdown skill under 32 KiB.'); return; }
  try {
    const content = await file.text();
    editSkill();
    const name = content.match(/^name:\s*([a-z0-9-]+)\s*$/m)?.[1];
    byId('skill-name').value = name || (file.name.toLowerCase() === 'skill.md' ? '' : file.name.toLowerCase().replace(/\.md$/, '').replace(/[^a-z0-9-]+/g, '-').slice(0,64));
    byId('skill-content').value = content;
    text('skills-status', 'Review the imported instructions and save the skill.');
  } catch (error) { text('skills-status', error.message); }
};
byId('skill-form').onsubmit = async event => {
  event.preventDefault();
  const skill = {scope:byId('skill-scope').value,name:byId('skill-name').value.trim(),content:byId('skill-content').value,enabled:byId('skill-enabled').checked,always:byId('skill-always').checked};
  if (!editedSkill && skillCatalog.some(entry => entry.name === skill.name && entry.scope === skill.scope) && !window.confirm(`Replace the existing ${skill.name} skill?`)) return;
  byId('skill-save').disabled = true;
  try { await request('/api/skills', 'PUT', skill); byId('skill-form').hidden = true; await loadSkills(); }
  catch (error) { text('skills-status', error.message); }
  finally { byId('skill-save').disabled = false; }
};

function openView(name, focus = false) {
  const wasConversationVisible = ['workspace', 'files'].includes(activeView) && !byId('main').hidden &&
    !byId('workspace-panel').hidden && document.querySelector('.editor').dataset.layout;
  activeView = name;
  document.querySelector('.editor').dataset.layout = name;
  for (const panel of document.querySelectorAll('[data-panel]')) {
    panel.hidden = panel.dataset.panel !== name && !(name === 'files' && panel.dataset.panel === 'workspace');
  }
  for (const control of document.querySelectorAll('button[data-view]')) {
    if (control.dataset.view === name) control.setAttribute('aria-current', 'page');
    else control.removeAttribute('aria-current');
  }
  byId('more-menu').toggleAttribute('data-active', ['agents', 'memory', 'history', 'skills'].includes(name));
  if (name === 'history') void openHistory();
  if (name === 'skills') void loadSkills();
  if (!wasConversationVisible && ['workspace', 'files'].includes(name)) {
    const timeline = byId('workspace-panel').querySelector('.timeline');
    timeline.scrollTop = timeline.scrollHeight;
  }
  if (focus) {
    const heading = document.querySelector(`[data-panel="${name}"] h1`);
    heading.tabIndex = -1;
    heading.focus();
  }
}

function fileTree(result) {
  const tree = { folders: new Map(), files: [] };
  function branch(parts) {
    let parent = tree;
    for (const part of parts) {
      if (!parent.folders.has(part)) parent.folders.set(part, { folders: new Map(), files: [] });
      parent = parent.folders.get(part);
    }
    return parent;
  }
  for (const path of result.folders) branch(path.split('/'));
  for (const path of result.files) {
    const parts = path.split('/');
    branch(parts.slice(0, -1)).files.push({ name: parts.at(-1), path });
  }
  return tree;
}

function fileRows(branch, prefix, filtering) {
  const rows = document.createDocumentFragment();
  const folders = [...branch.folders].sort(([a], [b]) => a.localeCompare(b, undefined, { numeric: true }));
  for (const [name, child] of folders) {
    const path = prefix + name;
    const row = element('li');
    const folder = element('details');
    folder.open = filtering || expandedFolders.has(path);
    const summary = element('summary');
    summary.title = path;
    summary.dataset.treePath = path;
    summary.dataset.treeFolder = 'true';
    summary.setAttribute('aria-haspopup', 'menu');
    summary.append(element('span', name));
    const contents = element('ul');
    let rendered = false;
    const showContents = async () => {
      if (!folder.open || rendered) return;
      rendered = true;
      if (filtering) {
        contents.append(fileRows(child, path + '/', true));
        return;
      }
      contents.replaceChildren(element('li', 'Loading…', 'helper'));
      try {
        const result = await request(`/api/files?path=${encodeURIComponent(path)}`);
        const local = {
          folders: new Map(result.folders.map((entry) => [entry.split('/').at(-1), null])),
          files: result.files.map((entry) => ({ name: entry.split('/').at(-1), path: entry })),
        };
        contents.replaceChildren(fileRows(local, path + '/', false));
        if (result.clipped) contents.append(element('li', 'Folder listing limited. Use the path filter or Open File.', 'helper'));
        else if (!contents.childElementCount) contents.append(element('li', 'Empty folder', 'helper'));
      } catch (error) {
        rendered = false;
        contents.replaceChildren(element('li', error.message, 'helper'));
      }
    };
    void showContents();
    folder.addEventListener('toggle', () => {
      if (!folder.isConnected) return;
      if (!filtering) {
        if (folder.open) expandedFolders.add(path);
        else expandedFolders.delete(path);
      }
      void showContents();
    });
    folder.append(summary, contents);
    row.append(folder);
    rows.append(row);
  }
  for (const { name, path } of branch.files) {
    const row = element('li');
    const open = button(name, `Open ${path}`, () => {
      openView('files');
      if (path !== selectedFile) void openFile(path);
      else if (fileDocument) byId('file-text').focus();
      else void openFile(path);
    });
    open.title = path;
    open.dataset.treePath = path;
    open.setAttribute('aria-haspopup', 'menu');
    open.setAttribute('aria-pressed', String(path === selectedFile));
    row.append(open);
    rows.append(row);
  }
  return rows;
}

async function loadFiles(generation = ++fileGeneration) {
  const query = byId('file-filter').value.trim();
  const filtering = Boolean(query);
  text('files-status', filtering ? 'Searching files and folders…' : 'Loading folder…');
  try {
    const result = await request(filtering ? `/api/files?q=${encodeURIComponent(query)}` : '/api/files');
    if (generation !== fileGeneration) return;
    const count = result.files.length + result.folders.length;
    text('files-status', result.clipped ? `${count} items shown · listing limited`
      : count ? `${count} item${count === 1 ? '' : 's'}` : filtering ? 'No files or folders match.' : 'Empty folder');
    byId('file-list').replaceChildren(fileRows(fileTree(result), '', filtering));
  } catch (error) { if (generation === fileGeneration) text('files-status', error.message); }
}

const treeMenu = byId('tree-menu');
const treeDialog = byId('tree-dialog');
const withinItem = (path, parent) => path === parent || path.startsWith(parent + '/');

function hideTreeMenu(restore = false) {
  if (treeMenu.hidden) return;
  treeMenu.hidden = true;
  if (restore) treeInvoker?.focus();
}

function showTreeMenu(target, x, y) {
  const path = target.dataset.treePath || '';
  const folder = !path || target.dataset.treeFolder === 'true';
  const actions = [];
  if (folder) actions.push(['create', 'New File', false], ['create', 'New Folder', true]);
  if (path) actions.push(['rename', 'Rename', folder], ['delete', 'Delete', folder]);
  treeInvoker = target;
  treeMenu.replaceChildren(...actions.map(([action, label, folder]) => {
    const item = button(label, '', () => startTreeEdit({ action, path, folder }, label), state?.busy || treeBusy);
    item.setAttribute('role', 'menuitem');
    if (action === 'delete') item.dataset.destructive = '';
    return item;
  }));
  treeMenu.hidden = false;
  treeMenu.style.left = `${Math.max(4, Math.min(x, innerWidth - treeMenu.offsetWidth - 4))}px`;
  treeMenu.style.top = `${Math.max(4, Math.min(y, innerHeight - treeMenu.offsetHeight - 4))}px`;
  (treeMenu.querySelector('button:not(:disabled)') || treeInvoker).focus();
}

function startTreeEdit(edit, label) {
  hideTreeMenu();
  treeRequest = edit;
  const removing = edit.action === 'delete';
  const input = byId('tree-name');
  input.value = edit.action === 'rename' ? edit.path.split('/').at(-1) : '';
  input.required = !removing;
  byId('tree-name-field').hidden = removing;
  text('tree-title', label);
  text('tree-detail', removing ? `Move ${edit.path} to the project’s recovery folder?` : edit.path || state.project);
  text('tree-submit', removing ? 'Move to Recovery' : edit.action === 'rename' ? 'Rename' : 'Create');
  text('tree-error', '');
  treeDialog.showModal();
  if (removing) byId('tree-cancel').focus();
  else { input.focus(); input.select(); }
}

byId('tree-form').onsubmit = async (event) => {
  event.preventDefault();
  if (treeBusy || !treeRequest) return;
  const { action, path, folder } = treeRequest;
  const affectsEditor = action !== 'create' && withinItem(selectedFile, path);
  if (affectsEditor && (fileDirty() || fileSaving)) {
    text('tree-error', 'Save or reload the open file before changing this item.');
    return;
  }
  const body = { ...treeRequest };
  if (action !== 'delete') body.name = byId('tree-name').value;
  treeBusy = true;
  byId('tree-cancel').disabled = true;
  byId('tree-submit').disabled = true;
  text('tree-error', '');
  try {
    const result = await request('/api/tree', 'POST', body);
    if (action === 'create' && path) expandedFolders.add(path);
    if (action !== 'create' && folder) {
      for (const item of [...expandedFolders]) {
        if (!withinItem(item, path)) continue;
        expandedFolders.delete(item);
        if (action === 'rename') expandedFolders.add(result.path + item.slice(path.length));
      }
    }
    if (affectsEditor && action === 'delete') {
      ++fileRead;
      selectedFile = '';
      fileDocument = undefined;
      byId('code-editor').hidden = true;
      text('preview-path', 'Choose a file in Explorer.');
      text('preview-status', '');
      text('cursor-position', '');
      updateFileSave();
    }
    if (affectsEditor && action === 'rename') void openFile(result.path + selectedFile.slice(path.length));
    const feedback = action === 'delete' ? `Moved to ${result.recovery}` : action === 'rename' ? `Renamed to ${result.path}` : `Created ${result.path}`;
    text('tree-feedback', feedback);
    byId('tree-feedback').hidden = false;
    treeDialog.close();
    byId('file-filter').value = '';
    await loadFiles();
  } catch (error) {
    text('tree-error', error.message);
  } finally {
    treeBusy = false;
    byId('tree-cancel').disabled = false;
    byId('tree-submit').disabled = false;
  }
};

byId('tree-cancel').onclick = () => treeDialog.close();
treeDialog.addEventListener('cancel', (event) => { if (treeBusy) event.preventDefault(); });
treeDialog.addEventListener('close', () => {
  if (treeInvoker?.isConnected) treeInvoker.focus();
  else byId('explorer-menu').focus();
});
byId('sidebar-files').addEventListener('contextmenu', (event) => {
  if (event.target.closest('input')) return;
  event.preventDefault();
  showTreeMenu(event.target.closest('[data-tree-path]') || byId('explorer-menu'), event.clientX, event.clientY);
});
byId('explorer-menu').onclick = (event) => {
  const bounds = event.currentTarget.getBoundingClientRect();
  showTreeMenu(event.currentTarget, bounds.left, bounds.bottom);
};
byId('sidebar-files').addEventListener('keydown', (event) => {
  if (event.key !== 'ContextMenu' && !(event.shiftKey && event.key === 'F10')) return;
  const target = event.target.closest('[data-tree-path], #explorer-menu');
  if (!target) return;
  event.preventDefault();
  const bounds = target.getBoundingClientRect();
  showTreeMenu(target, bounds.left, bounds.bottom);
});
treeMenu.addEventListener('keydown', (event) => {
  if (event.key === 'Escape') { event.preventDefault(); hideTreeMenu(true); return; }
  if (event.key === 'Tab') { hideTreeMenu(true); return; }
  if (!['ArrowUp', 'ArrowDown'].includes(event.key)) return;
  const items = [...treeMenu.querySelectorAll('button:not(:disabled)')];
  if (!items.length) return;
  event.preventDefault();
  const index = items.indexOf(document.activeElement);
  items[(index + (event.key === 'ArrowUp' ? -1 : 1) + items.length) % items.length].focus();
});
document.addEventListener('pointerdown', (event) => {
  if (!event.target.closest('#tree-menu')) hideTreeMenu();
});
window.addEventListener('resize', () => hideTreeMenu());

const editableText = (value) => value.replace(/\r\n?/g, '\n');
const fileDirty = () => fileDocument && byId('file-text').value !== editableText(fileDocument.value);

function updateFileSave() {
  byId('save-file').disabled = Boolean(state?.busy || fileSaving || !fileDocument?.revision || !fileDirty());
  byId('reload-file').disabled = !selectedFile || fileSaving;
}

function updateCursor() {
  const editor = byId('file-text');
  const before = editor.value.slice(0, editor.selectionStart);
  const line = before.split('\n').length;
  text('cursor-position', `Ln ${line}, Col ${before.length - before.lastIndexOf('\n')}`);
}

function updateLines() {
  const editor = byId('file-text');
  const lines = editor.value.split('\n').length;
  if (lines !== fileLineCount) {
    fileLineCount = lines;
    text('line-numbers', Array.from({ length: lines }, (_, line) => line + 1).join('\n'));
  }
  byId('code-gutter').scrollTop = editor.scrollTop;
  updateCursor();
  updateFileSave();
}

async function openFile(path, reload = false) {
  if (fileSaving || (fileDirty() && !window.confirm(reload
    ? 'Discard unsaved edits and reload this file?'
    : 'Discard unsaved edits and open another file?'))) return;
  const generation = ++fileRead;
  const previous = selectedFile;
  const old = fileDocument;
  selectedFile = path;
  for (const item of byId('file-list').querySelectorAll('button')) item.setAttribute('aria-pressed', String(item.title === path));
  text('preview-path', path);
  text('preview-status', 'Opening file…');
  text('cursor-position', '');
  byId('code-editor').hidden = true;
  fileDocument = undefined;
  updateFileSave();
  try {
    const data = await request(`/api/file?path=${encodeURIComponent(path)}`);
    if (generation !== fileRead) return;
    fileDocument = data;
    const editor = byId('file-text');
    editor.value = editableText(data.value);
    editor.readOnly = !data.revision;
    editor.setSelectionRange(0, 0);
    editor.scrollTop = 0;
    editor.scrollLeft = 0;
    byId('code-editor').hidden = false;
    updateLines();
    if (activeView === 'files') editor.focus();
    text('preview-status', data.clipped ? 'Read-only preview · first 128 KiB' : 'UTF-8');
  } catch (error) {
    if (generation !== fileRead) return;
    text('preview-status', error.message);
    if (reload && previous === path && old) {
      fileDocument = old;
      byId('code-editor').hidden = false;
      updateLines();
    }
  } finally {
    if (generation === fileRead) updateFileSave();
  }
}

async function saveProjectFile() {
  if (byId('save-file').disabled) return;
  const editor = byId('file-text');
  const original = fileDocument.value;
  let value = editor.value;
  if (original.includes('\r\n') && !original.replaceAll('\r\n', '').includes('\n')) {
    value = value.replaceAll('\n', '\r\n');
  }
  fileSaving = true;
  text('preview-status', 'Saving…');
  updateFileSave();
  try {
    fileDocument = await request(`/api/file?path=${encodeURIComponent(selectedFile)}`, 'PUT', { value, revision: fileDocument.revision });
    text('preview-status', fileDirty() ? 'Unsaved changes' : 'Saved');
  } catch (error) {
    text('preview-status', error.message);
  } finally {
    fileSaving = false;
    updateFileSave();
  }
}

const commands = [
  ['open', 'Open folder', 'Ctrl+O'],
  ['open-file', 'Open file', 'Ctrl+Shift+O'],
  ['new', 'New session', 'Ctrl+N'],
  ['reopen', 'Reopen closed session', 'Ctrl+Shift+T'],
  ['run', 'Run current task', 'Ctrl+Enter'],
  ['stop', 'Stop active agent', ''],
  ['files', 'Show project files', ''],
  ['memory', 'Show project memory', ''],
  ['history', 'Search chat history', ''],
  ['skills', 'Manage skills', ''],
  ['git', 'Show source control', ''],
  ['agents', 'Show provider settings', ''],
  ['save', 'Save current file', 'Ctrl+S'],
];

function command(name) {
  if (welcomeScreen && !['open', 'open-file'].includes(name)) return;
  closeMenus();
  const dialog = byId('palette');
  if (name !== 'palette' && dialog.open) dialog.close();
  switch (name) {
    case 'open':
    case 'open-file':
      if (desktop && !fileSaving && ((!dirty() && !fileDirty()) || window.confirm('Discard unsaved edits before opening a new file or folder?'))) {
        location.assign(name === 'open-file' ? '/_relay/open-file' : '/_relay/open-project');
      }
      break;
    case 'new':
      void openSession();
      break;
    case 'reopen':
      void openSession(true);
      break;
    case 'run':
      openView('workspace');
      if (!byId('run').disabled) byId('task-form').requestSubmit(byId('run'));
      break;
    case 'stop':
      if (!byId('stop').hidden) byId('stop').click();
      break;
    case 'save':
      if (activeView === 'files') void saveProjectFile();
      else if (!byId('save').disabled) byId('save').click();
      else openView('memory', true);
      break;
    case 'refresh-files':
      void loadFiles();
      break;
    case 'palette':
      if (!dialog.open) {
        byId('palette-search').value = '';
        renderPalette();
        dialog.showModal();
        byId('palette-search').focus();
      }
      break;
    case 'close-palette': break;
    default: openView(name, true);
  }
}

function renderPalette() {
  const query = byId('palette-search').value.trim().toLowerCase();
  const items = commands.filter(([id, label]) => (desktop || !['open', 'open-file'].includes(id)) && label.toLowerCase().includes(query));
  const results = byId('palette-results');
  results.replaceChildren(...items.map(([id, label, shortcut]) => {
    const row = element('li');
    const action = button(label, '', () => command(id));
    if (shortcut) action.append(element('kbd', shortcut));
    row.append(action);
    return row;
  }));
  if (!items.length) results.append(element('li', 'No commands found.', 'helper'));
}

for (const element of document.querySelectorAll('[data-native]')) element.hidden = !desktop;
document.addEventListener('click', (event) => {
  const action = event.target.closest('button[data-view], [data-command]');
  if (action?.dataset.view) { closeMenus(); openView(action.dataset.view, true); }
  if (action?.dataset.command) command(action.dataset.command);
  if (!event.target.closest('.menu')) closeMenus();
});
for (const menu of document.querySelectorAll('.menu')) {
  menu.addEventListener('toggle', () => {
    if (menu.open) for (const other of document.querySelectorAll('.menu[open]')) if (other !== menu) other.open = false;
  });
}
document.addEventListener('keydown', (event) => {
  if (event.key === 'Escape') closeMenus(true);
  if (treeDialog.open || !treeMenu.hidden || ['account-dialog','models-dialog','remove-account-dialog'].some((id) => byId(id).open)) return;
  if (!event.ctrlKey || event.altKey || event.repeat || !state) return;
  const key = event.key.toLowerCase();
  const action = event.shiftKey ? ({p:'palette', t:'reopen', o: desktop ? 'open-file' : ''})[key] :
    ({ o: desktop ? 'open' : '', n: 'new', s: 'save', enter: 'run' })[key];
  if (action) { event.preventDefault(); command(action); }
});
byId('session-tabs').onkeydown = (event) => {
  if (!['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(event.key)) return;
  const tabs = state?.sessions ?? [];
  const current = tabs.findIndex((session) => session.id === state.session);
  if (current < 0) return;
  event.preventDefault();
  const neighbor = event.key === 'Home' ? 0 : event.key === 'End' ? tabs.length - 1 :
    (current + (event.key === 'ArrowLeft' ? -1 : 1) + tabs.length) % tabs.length;
  void changeSession(tabs[neighbor].id).then(() => byId(`session-${tabs[neighbor].id}`)?.focus());
};
byId('file-filter').oninput = () => {
  const generation = ++fileGeneration;
  clearTimeout(fileSearchTimer);
  fileSearchTimer = setTimeout(() => { if (generation === fileGeneration) void loadFiles(generation); }, 200);
};
byId('file-text').addEventListener('input', () => {
  updateLines();
  text('preview-status', fileDirty() ? state?.busy ? 'Unsaved changes · save after the active run' : 'Unsaved changes' : 'UTF-8');
});
byId('file-text').addEventListener('scroll', () => { byId('code-gutter').scrollTop = byId('file-text').scrollTop; });
byId('file-text').addEventListener('selectionchange', updateCursor);
byId('save-file').onclick = () => void saveProjectFile();
byId('reload-file').onclick = () => void openFile(selectedFile, true);
window.addEventListener('beforeunload', (event) => {
  if (fileDirty()) event.preventDefault();
});
byId('palette-search').oninput = renderPalette;
byId('palette-search').onkeydown = (event) => {
  if (event.key === 'Enter' || event.key === 'ArrowDown') {
    event.preventDefault();
    const first = byId('palette-results').querySelector('button');
    if (event.key === 'Enter') first?.click();
    else first?.focus();
  }
};
byId('palette-results').onkeydown = (event) => {
  if (!['ArrowUp', 'ArrowDown'].includes(event.key)) return;
  const items = [...byId('palette-results').querySelectorAll('button')];
  if (!items.length) return;
  event.preventDefault();
  const index = items.indexOf(document.activeElement);
  if (event.key === 'ArrowUp' && index === 0) byId('palette-search').focus();
  else items[Math.min(items.length - 1, Math.max(0, index + (event.key === 'ArrowDown' ? 1 : -1)))].focus();
};

try {
  if (welcomeScreen) {
    byId('welcome').hidden = false;
    byId('menus').hidden = true;
    byId('project-command').hidden = true;
    byId('connection').hidden = true;
    document.querySelector('.statusbar').hidden = true;
  } else {
  await refresh();
  byId('main').hidden = false;
  openView('workspace');
  if (initialFile) {
    const ancestors = initialFile.split('/').slice(0, -1);
    for (let index = 1; index <= ancestors.length; index++) {
      expandedFolders.add(ancestors.slice(0, index).join('/'));
    }
    openView('files');
    void openFile(initialFile);
  }
  void loadFiles();
  await loadNote();
  setInterval(async () => {
    if (pending || runningPoll) return;
    runningPoll = true;
    try { await refresh(); }
    catch { text('connection', 'Reconnecting…'); }
    finally { runningPoll = false; }
  }, 1100);
  }
} catch (error) {
  text('connection', 'Disconnected');
  showError(error.message);
}
