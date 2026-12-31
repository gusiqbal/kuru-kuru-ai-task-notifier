// What every theme shares. A theme is a page of its own, which adds its colours, leaving, current(), tell() and place()
// and then calls start().
const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;
const $ = id => document.getElementById(id);
const main = document.querySelector('main'), body = document.body.classList;
const put = (el, text) => { if (el.textContent !== text) el.textContent = text; };

function detail({ phase, ended }) {
  if (phase === 'running') return 'Running';
  if (phase === 'waiting') return 'Waiting for your answer';
  return `${phase === 'finished' ? 'Finished' : 'Stopped'} ${clock(ended)}`;
}

// The time, with the day in front when that is not today.
function clock(at) {
  const date = new Date(at), today = date.toDateString() === new Date().toDateString();
  return date.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', ...(!today && { weekday: 'short' }) });
}

function drawUsage(usage) {
  for (const row of document.querySelectorAll('.limit')) {
    const { utilization, resets_at } = usage?.Ok?.[row.id] ?? {};
    row.hidden = utilization == null;
    if (row.hidden) continue;
    row.querySelector('meter').value = utilization;
    put(row.querySelector('b'), `${Math.round(utilization)}%`);
    row.querySelector('.resets').hidden = !resets_at;
    put(row.querySelector('strong'), resets_at ? clock(resets_at) : '');
  }
  put($('nolimits'), usage?.Err ?? (usage ? 'No plan limits for this Claude sign-in.' : 'Reading plan usage'));
  $('nolimits').hidden = !!document.querySelector('.limit:not([hidden])');
}

// Rows and cards are updated in place: rebuilding them would pop old cards up again and drop keyboard focus.
function draw({ rows, error, usage }) {
  drawUsage(usage);
  // The cards of ended tasks after all others and in the order they ended, so that a new one always comes out on top.
  const over = row => ['finished', 'stopped'].includes(row.phase);
  rows.sort((a, b) => (over(a) && a.ended) - (over(b) && b.ended));
  const shown = new Map([...document.querySelectorAll('li:not(.gone)')].map(li => [li.dataset.id, li]));
  const below = {};
  for (const row of rows) {
    const ended = over(row), look = ended ? `ended ${row.phase}` : row.phase;
    const list = (ended && $('ended')) || $('tasks');
    let li = shown.get(row.id);
    if (li?.classList.contains('ended') !== ended) {
      const old = li;
      li = $(ended ? 'card' : 'row').content.firstElementChild.cloneNode(true);
      li.dataset.id = row.id;
      // A task keeps its colour while it is listed, and no two share one until there are more than seven.
      const worn = [...document.querySelectorAll('li')].map(other => other.style.getPropertyValue('--ball'));
      const free = colours.find(c => !worn.includes(c)) ?? colours[worn.length % colours.length];
      li.style.setProperty('--ball', old?.style.getPropertyValue('--ball') ?? free);
      if (ended) li.querySelector('button').onclick = () => invoke('dismiss', { id: row.id });
      old?.remove();
      below[list.id] ? below[list.id].before(li) : list.append(li); // The oldest task stands at the bottom.
    }
    below[list.id] = li;
    shown.delete(row.id);
    if (li.className !== look) li.className = look;
    li.title = `${row.name} (${row.folder})`;
    put(li.querySelector('.name'), row.name);
    put(li.querySelector(ended ? '.detail span' : '.detail'), detail(row));
    if (ended) put(li.querySelector('.folder'), `in ${row.folder}`);
  }
  // Only cards leave the list, each with a transition of its own.
  shown.forEach(li => {
    li.classList.add('gone');
    setTimeout(() => li.remove(), leaving);
  });
  tell(rows, error);
  place();
}

async function loadSounds() {
  const { yours, system, chosen, volume, playable } = await invoke('sounds');
  const name = path => path.split(/[\\/]/).pop().replace(/\.[^.]+$/, '');
  const group = (label, files) => {
    const g = document.createElement('optgroup');
    g.label = label;
    g.append(...files.map(f => new Option(name(f), f)));
    return g;
  };
  $('sound').replaceChildren(
    new Option('No sound', ''),
    ...(yours.length ? [group('Your sounds', yours)] : []),
    group('System sounds', system),
  );
  $('sound').value = chosen ?? '';
  $('volume').value = volume;
  drawVolume();
  put($('current'), current(chosen && name(chosen), volume));
  $('file').accept = playable.map(ending => '.' + ending).join(',');
}

// While the bar moves. The sound plays when it is let go.
function drawVolume() {
  const { value } = $('volume');
  $('volume').style.setProperty('--volume', value);
  put($('percent'), `${value}%`);
}

async function run(command, ...rest) {
  put($('problem'), '');
  try { await invoke(command, ...rest); } catch (e) { put($('problem'), String(e)); }
  await loadSounds();
}

$('sound').onchange = $('again').onclick = () => run('choose', { path: $('sound').value });
$('volume').oninput = drawVolume;
$('volume').onchange = () => run('set_volume', { volume: +$('volume').value });
$('upload').onclick = () => $('file').click();
$('file').onchange = async () => {
  const [file] = $('file').files;
  if (!file) return;
  // Headers only carry ASCII, so other letters in the name travel as JSON escapes.
  const name = JSON.stringify(file.name).replace(/[^ -~]/g, c => '\\u' + c.charCodeAt(0).toString(16).padStart(4, '0'));
  await run('upload', await file.arrayBuffer(), { headers: { name } });
  $('file').value = '';
};
$('quit').onclick = () => invoke('quit');

$('motion').checked = !localStorage.still;
($('motion').onchange = () => {
  localStorage.still = $('motion').checked ? '' : 1;
  body.toggle('still', !$('motion').checked);
})();

// Every page opens with its settings out when the address names this control, so the way back is right there.
$('theme').onchange = () => {
  localStorage.theme = $('theme').value;
  location.replace(`${$('theme').value}.html${awake ? '?awake' : ''}#theme`);
};

// Full contrast for the first seconds, so a fresh start shows where the overlay sits, and for anyone on the keyboard.
// Asked here and not in the styles, where WebKit misses :has(:focus-visible) when the window becomes active again.
// The app only tells when the pointer comes or goes, so a change of theme hands on whether it is here.
let awake = !!location.search, settled = false;
const wake = () => body.toggle('awake', awake || !settled || document.querySelector(':focus-visible'));
addEventListener('focus', wake, true);
addEventListener('blur', wake, true);

function start() {
  setTimeout(() => { settled = true; place(); wake(); }, 4000);
  main.style.maxHeight = `${screen.availHeight * .8}px`;
  new ResizeObserver(place).observe(main);
  // Placed first: the overlay may have been dragged to the other side since.
  listen('awake', e => { awake = e.payload; place().finally(wake); });
  listen('tasks', e => draw(e.payload)).then(() => invoke('tasks')).then(draw);
  loadSounds();
}
