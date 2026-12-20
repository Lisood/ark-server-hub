// Keep a trial local to its card. A newer render of the same card supersedes all its reads.
function showBreeding(id, root, reviewRates) {
  const connection = epoch;
  const node = (tag, text, css) => {
    const item = document.createElement(tag);
    if (text !== undefined) item.textContent = text;
    if (css) item.className = css;
    return item;
  };
  const button = (text, run) => {
    const b = node('button', text);
    b.type = 'button';
    b.onclick = run;
    return b;
  };
  const seconds = value => {
    if (value < 1) return '<1s';
    const n = Math.round(value);
    return Math.floor(n / 3600) + 'h ' + Math.floor(n / 60) % 60 + 'm ' + n % 60 + 's';
  };
  const rateNames = ['hatch', 'growth', 'interval', 'amount'];
  const keys = ['EggHatchSpeedMultiplier', 'BabyMatureSpeedMultiplier', 'BabyCuddleIntervalMultiplier', 'BabyImprintAmountMultiplier'];
  const labels = ['Hatch or gestation', 'Growth', 'Care interval', 'Imprint amount'];
  const names = {
    saved: 'Saved rates', next: 'Next start before live overrides',
    live: 'Current live target', after: 'After the profile change',
    trial: 'Your trial', suggested: 'Suggested rates'
  };
  const panel = node('div', undefined, 'history');
  const form = node('form');
  const creatures = node('div', undefined, 'ranges');
  const fields = node('div', undefined, 'ranges');
  const actions = node('div', undefined, 'ranges');
  const status = node('p');
  status.setAttribute('role', 'status');
  const results = node('div', undefined, 'charts');
  const reset = button('Reload saved rates', () => read(true));
  const compare = node('button', 'Compare rates', 'go');
  compare.type = 'submit';
  actions.append(compare, reset);
  form.append(creatures, fields, actions);
  const intro = node('p', 'Estimates for standard creatures. Assumes immediate care and constant rates. Game builds and mods can change results.');
  panel.append(intro, form, status, results);
  root.replaceChildren(panel);

  let mask = 15, request, baseline, inputs = [];
  const active = () => connection === epoch && panel.parentNode === root && root.isConnected !== false;
  function invalidate() {
    if (request) request.abort();
    request = undefined;
    results.replaceChildren();
    status.textContent = mask ? 'Compare to update the estimates.' : 'Select at least one creature.';
    compare.disabled = !mask;
  }
  function useRates(rates) {
    inputs.forEach((input, i) => { input.value = String(rates[i]); });
  }
  function controls(data) {
    mask = data.selection;
    creatures.replaceChildren();
    data.species.forEach((species, i) => {
      const bit = 1 << i;
      const toggle = button(species.name, () => {
        mask ^= bit;
        toggle.setAttribute('aria-pressed', String(!!(mask & bit)));
        invalidate();
      });
      const variant = species.variant ? species.variant + ' variant · ' : '';
      const build = species.verifiedBuild ? 'ASA build ' + species.verifiedBuild : 'ASA build unverified';
      toggle.title = variant + (species.class || species.name) + ' · ' + build;
      toggle.setAttribute('aria-pressed', String(!!(mask & bit)));
      creatures.append(toggle);
    });
    fields.replaceChildren();
    inputs = labels.map((caption, i) => {
      const label = node('label', caption + ' × ');
      const input = node('input');
      input.type = 'text';
      input.inputMode = 'decimal';
      input.autocomplete = 'off';
      input.maxLength = 24;
      input.size = 8;
      input.title = data.keys[i];
      input.oninput = invalidate;
      label.append(input);
      fields.append(label);
      return input;
    });
    useRates(data.scenarios.find(s => s.kind === 'trial').rates);
  }
  // The reviewed host file includes pending edits. Check every rate, including
  // settings omitted from the proposed patch, and refuse ambiguous duplicates.
  function matchesGame(file, saved) {
    if (file?.name !== 'Game.ini' || file.waitingForNextStart !== false || typeof file.content !== 'string') return false;
    const expected = new Map(keys.map((key, i) => [key.toLowerCase(), saved[i]]));
    let inside = false, tuningSeen = false;
    for (const line of file.content.split(/\r\n?|\n/)) {
      if (line.trim().startsWith('[')) {
        inside = line.trim().toLowerCase() === '[/script/shootergame.shootergamemode]';
        continue;
      }
      const eq = line.indexOf('=');
      if (!inside || eq < 0) continue;
      const key = line.slice(0, eq).trim().toLowerCase(), value = line.slice(eq + 1).trim();
      if (key === 'busesingleplayersettings') {
        if (tuningSeen || !/^(?:false|0)$/i.test(value)) return false;
        tuningSeen = true;
      } else if (expected.has(key)) {
        if (!/^(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?$/i.test(value) || Number(value) !== expected.get(key)) return false;
        expected.set(key, null);
      }
    }
    return [...expected.values()].every(n => n === null || n === 1);
  }
  function draw(data, reviewPath) {
    const version = data.referenceVersion ? 'Dataset v' + data.referenceVersion +
      (data.referenceChecked ? ' (' + data.referenceChecked + ')' : '') + ' · ' : '';
    const build = data.verifiedGameBuild ? 'Verified ASA build ' + data.verifiedGameBuild : 'No ASA build verified yet';
    const source = data.referenceSource ? ' · Source: ' + data.referenceSource + '.' : '.';
    const limits = Array.isArray(data.limitations) && data.limitations.length ? ' ' + data.limitations.join(' ') :
      ' Estimates for standard creatures. Assumes immediate care and constant rates. Game builds and mods can change results.';
    intro.textContent = version + build + source + limits;
    const change = data.transition ? ' Profile changes ' + new Date(data.transition).toLocaleString() +
      '. The two schedules are separate estimates. Mid-growth effects are unknown.' : '';
    status.textContent = data.limiting + ' matures first. The suggestion allows at least 5% of growth after first care.' +
      change + ' Updated ' + new Date(data.snapshot).toLocaleTimeString() + '.';
    results.replaceChildren();
    const trial = data.scenarios.find(s => s.kind === 'trial');
    const saved = data.scenarios.find(s => s.kind === 'saved').rates;
    // Re-run the same preview at review and at approval. This re-reads both INIs
    // on the server, including user overrides, the queue and live profiles.
    const signature = ({snapshot, ...scenario}) => JSON.stringify(scenario);
    const reviewed = signature(data);
    async function validate(current) {
      const stale = () => Error('Breeding settings changed or could not be verified. Reload saved rates and compare again.');
      if (!active() || data.queued !== false || !matchesGame(current, saved)) throw stale();
      const controller = new AbortController();
      const timer = setTimeout(() => controller.abort(), FETCH_LIMIT);
      try {
        const reply = await api(reviewPath, controller.signal);
        if (active() && reply.status === 401) signOut('Access refused. Connect again.');
        if (!reply.ok || signature(await reply.json()) !== reviewed || !active()) throw stale();
      } catch {
        throw stale();
      } finally {
        clearTimeout(timer);
      }
    }
    for (const scenario of data.scenarios) {
      const box = node('details');
      results.append(box);
      box.open = scenario.kind === 'trial' || scenario.kind === 'suggested';
      box.append(node('summary', names[scenario.kind]));
      if (scenario.unavailable) {
        box.append(node('p', 'These rates are unavailable. Check the host settings.'));
      } else {
        box.append(node('p', labels.map((name, i) => name + ' ×' + scenario.rates[i]).join(' · ')));
        if (scenario.warning) box.append(node('p', scenario.warning));
        for (const row of scenario.rows) {
          const line = node('p');
          line.append(node('strong', row.name), ' · ' + (row.gestates ? 'Gestation ' : 'Incubation ') + seconds(row.birthSeconds) +
            ' · Growth ' + seconds(row.growthSeconds), node('br'), 'First care ' + seconds(row.firstCareSeconds) +
            ' after birth · ' + (row.interactions ? row.interactions + ' opportunities · ' +
              row.imprintLabel + ' imprint · ' + seconds(row.lastCareMarginSeconds) + ' from last care to maturity' :
              'No care before maturity'));
          if (row.nearBoundary) line.append(node('strong', ' Care falls within 1s of maturity. The count may vary.'));
          box.append(line);
        }
        if (scenario.kind !== 'trial') {
          box.append(button('Try these rates', () => {
            useRates(scenario.rates);
            read(false);
          }));
        }
        if (reviewPath && reviewRates && !scenario.warning &&
            (scenario === trial || (scenario.kind === 'suggested' && scenario.rates.some((n, i) => n !== trial.rates[i])))) {
          if (data.queued !== false || !scenario.changedRates) {
            box.append(node('p', 'Resolve queued settings and reload before reviewing edits.'));
          } else if (scenario.changedRates.length) {
            const edits = scenario.changedRates.map(i => ({key:keys[i], value:String(scenario.rates[i])}));
            reviewRates(box, id, 'game', '/Script/ShooterGame.ShooterGameMode', edits, validate);
          }
        }
      }
    }
  }
  async function read(reload) {
    if (connection !== epoch || panel.parentNode !== root) return;
    if (request) request.abort();
    const params = new URLSearchParams();
    if (!reload) {
      if (!mask || inputs.length !== 4) return;
      params.set('species', String(mask));
      for (let i = 0; i < inputs.length; i++) {
        const value = inputs[i].value.trim();
        const n = Number(value);
        if (!/^(?:\d+\.?\d*|\.\d+)(?:e[+-]?\d+)?$/i.test(value) ||
            !(n >= 0.000001 && n <= 1000000 || i === 3 && n === 0)) {
          status.textContent = labels[i] + ' requires a number from 0.000001 to 1000000' + (i === 3 ? ' or zero.' : '.');
          inputs[i].focus();
          return;
        }
        params.set(rateNames[i], String(n));
      }
    }
    const mine = new AbortController();
    request = mine;
    const current = () => request === mine && active();
    const timer = setTimeout(() => mine.abort(), FETCH_LIMIT);
    compare.disabled = true;
    results.replaceChildren();
    status.textContent = 'Reading breeding rates…';
    try {
      const path = 'servers/' + encodeURIComponent(id) + '/breeding' + (reload ? '' : '?' + params.toString());
      const reply = await api(path, mine.signal);
      if (!current()) return;
      if (reply.status === 401) return signOut('Access refused. Connect again.');
      if (!reply.ok) {
        status.textContent = reply.status === 403 ? 'This account cannot view breeding rates.' :
          'Breeding preview unavailable. Check the host’s installation and rate settings, then reload.';
        return;
      }
      const data = await reply.json();
      if (!current()) return;
      if (data.id !== id || data.selection !== (reload ? 15 : mask) ||
          data.species.length !== 8 || data.keys.length !== 4 ||
          !keys.every((name, i) => name === data.keys[i])) throw new Error('Unexpected preview');
      const saved = data.scenarios.find(s => s.kind === 'saved').rates;
      for (const scenario of data.scenarios) {
        if (scenario.unavailable) continue;
        if (scenario.rates.length !== 4 || !scenario.rates.every(Number.isFinite)) throw new Error('Unexpected rates');
        if (scenario.changedRates && !scenario.changedRates.every(i =>
          Number.isInteger(i) && i >= 0 && i < keys.length && scenario.rates[i] !== saved[i])) throw new Error('Unexpected edit');
      }
      if (reload) {
        baseline = saved;
        controls(data);
      } else if (saved.some((n, i) => n !== baseline[i])) {
        status.textContent = 'The saved breeding rates changed. Reload saved rates before comparing.';
        return;
      }
      draw(data, reload ? null : path);
    } catch {
      if (current()) {
        results.replaceChildren();
        status.textContent = 'Could not read breeding estimates. Reload saved rates to retry.';
      }
    } finally {
      clearTimeout(timer);
      if (current()) {
        request = undefined;
        compare.disabled = !mask || !inputs.length;
      }
    }
  }
  form.onsubmit = event => {
    event.preventDefault();
    read(false);
  };
  read(true);
}
