// These panels are built only on request and discarded whenever the selection changes.
function appendHistoryEvents(root, events) {
  const list = document.createElement('details');
  const heading = document.createElement('summary');
  heading.textContent = events.length + ' recorded events';
  list.append(heading);
  for (const e of events.slice(0, 501)) {
    const item = document.createElement('div');
    item.textContent = new Date(e.at * 1000).toLocaleString() + ' · ' + e.label;
    list.append(item);
  }
  root.append(list);
}

function operationDetails(id) {
  const box = document.createElement('details');
  box.className = 'history';
  const title = document.createElement('summary');
  title.textContent = 'Server tools';
  const buttons = document.createElement('div');
  const output = document.createElement('div');
  box.append(title, buttons, output);
  const mine = epoch;
  const selected = root => mine === epoch && box.open && box.contains(root) && cards.get(id)?.operations === box;
  function add(root, tag, text) {
    const element = document.createElement(tag);
    element.textContent = text;
    root.append(element);
    return element;
  }
  function button(root, text, run) {
    const b = add(root, 'button', text);
    b.type = 'button';
    b.onclick = async () => {
      if (!selected(b) || listStale || b.disabled) return;
      b.disabled = true;
      try { await run(); }
      catch (e) {
        if (selected(b)) add(output, 'p', e instanceof Error ? e.message : 'Request failed. Refresh and retry.');
      } finally { b.disabled = false; }
    };
    return b;
  }
  async function read(root, path, body, host = false) {
    if (!selected(root) || listStale) throw Error('Refresh the server list first.');
    const controller = new AbortController();
    const timeout = setTimeout(() => controller.abort(), FETCH_LIMIT);
    try {
      const r = await api(path, controller.signal, body, host);
      if (!selected(root)) throw Error('Selection changed.');
      if (r.status === 401) { signOut('Access refused. Connect again.'); throw Error('Session ended.'); }
      if (r.status === 409) throw Error('Settings changed. Refresh and review again before applying.');
      if (!r.ok) throw Object.assign(Error(r.status === 403 ? 'This action requires additional host permissions.' : 'The host refused this request. Refresh and check the server state.'), {status:r.status});
      const data = await r.json();
      if (!selected(root) || listStale) throw Error('Refresh the server list first.');
      return data;
    } finally { clearTimeout(timeout); }
  }
  const profile = (key, suffix) => 'servers/' + encodeURIComponent(key) + '/' + suffix;
  const showMods = mods => mods?.map(m => m.id + (m.passive ? ' passive' : '') + (m.dev ? ' dev' : '')).join(', ') || 'None';
  async function startup(key, root) {
    const data = await read(root, profile(key, 'startup'));
    if (data.id !== key) throw Error('Server changed.');
    for (const line of data.changes) add(root, 'p', line);
    add(root, 'p', 'Last game-ready mods · ' + (data.readyMods ? showMods(data.readyMods) : 'No baseline'));
    add(root, 'p', 'Next launch · ' + showMods(data.nextMods));
    if (data.emptyModRisk) add(root, 'strong', data.holdEmptyMods ? 'Held because all active mods disappeared.' : 'Warning · No active mods remain.');
    add(root, 'p', data.holdEmptyMods ? 'Empty-list hold enabled.' : 'Warn only when all active mods disappear.');
    if (watchOnly) return;
    if (cards.get(key)?.snapshot.state === 'Stopped' && data.emptyModRisk && data.holdEmptyMods && /^[a-f0-9]{16}$/.test(data.emptyStartRevision || '')) {
      button(root, 'Start once without active mods', async () => {
        if (watchOnly || !confirm(cards.get(key).serverName + '\nStarting without active mods can permanently remove structures, creatures and items. Check your backup first. Start this stopped server once? The hold will stay enabled.')) return;
        const path = 'profiles/' + encodeURIComponent(key);
        const current = await read(root, path + '/stats/startup', undefined, true);
        if (current.profileId !== key || !current.hostId || current.emptyStartRevision !== data.emptyStartRevision)
          throw Error('The reviewed launch changed. Refresh before starting.');
        const requestId = Array.from(crypto.getRandomValues(new Uint8Array(16)), n => n.toString(16).padStart(2, '0')).join('');
        await read(root, path + '/start', {hostId:current.hostId, requestId, emptyStartRevision:current.emptyStartRevision}, true);
        root.replaceChildren();
        add(root, 'p', 'Start requested. The empty-list hold stays enabled.');
      });
    }
    if (data.nextMods?.length) {
      const notes = add(root, 'div', '');
      button(root, 'Check installed files with CurseForge', async () => {
        const report = await read(notes, 'profiles/' + encodeURIComponent(key) + '/stats/mod-requirements', undefined, true);
        if (report.profileId !== key) throw Error('Server changed.');
        notes.replaceChildren();
        for (const note of report.notes) add(notes, 'p', note);
      });
    }
    button(root, data.holdEmptyMods ? 'Turn off hold' : 'Hold starts on empty mod list', async () => {
      if (watchOnly || !confirm(cards.get(key).serverName + '\n' + (data.holdEmptyMods ? 'Allow starts with no active mods?' : 'Hold starts if all active mods disappear?'))) return;
      const path = 'profiles/' + encodeURIComponent(key) + '/mods';
      const current = await read(root, path, undefined, true);
      if (current.profileId !== key || !current.hostId || !current.revision || current.holdEmptyMods !== data.holdEmptyMods)
        throw Error('Settings changed or the host needs an upgrade. Refresh before editing.');
      const requestId = Array.from(crypto.getRandomValues(new Uint8Array(16)), n => n.toString(16).padStart(2, '0')).join('');
      await read(root, path + '/update', {hostId:current.hostId, requestId, baseRevision:current.revision, holdEmptyMods:!data.holdEmptyMods}, true);
      root.replaceChildren();
      await startup(key, root);
    });
  }

  // Re-read the effective host file for review. Omit per-key bases so the host
  // requires the entire reviewed revision, including any pending edits.
  function reviewRates(root, key, file, section, edits, validate) {
    if (watchOnly) return;
    const entry = cards.get(key);
    const checkTarget = () => {
      if (!entry || watchOnly || cards.get(key) !== entry || !selected(root) || listStale)
        throw Error('Server list changed. Review the settings again.');
    };
    const path = 'profiles/' + encodeURIComponent(key) + '/ini';
    const review = add(root, 'div', '');
    button(review, 'Review changes for ' + cards.get(key).serverName, async () => {
      if (watchOnly) return;
      const host = await read(review, path + '?file=' + file, undefined, true);
      checkTarget();
      const current = host.file;
      if (!host.hostId || host.profileId !== key || !current?.revision || typeof current.content !== 'string' ||
          (file === 'gus' && !current.content.trim())) throw Error('Cannot review this settings file.');
      if (validate) await validate(current, host.hostId);
      checkTarget();
      const lines = current.content.split(/\r\n?|\n/);
      const rows = [];
      for (const edit of edits) {
        let inSection = false, old, spelling = edit.key;
        for (const line of lines) {
          if (line.trim().startsWith('[')) {
            inSection = line.trim().toLowerCase() === '[' + section.toLowerCase() + ']';
            continue;
          }
          const eq = line.indexOf('=');
          if (!inSection || eq < 0 || line.slice(0, eq).trim().toLowerCase() !== edit.key.toLowerCase()) continue;
          const value = line.slice(eq + 1).trim();
          if (old !== undefined || !/^(?:-?\d+(?:\.\d+)?(?:e[+-]?\d+)?|true|false)$/i.test(value))
            throw Error('Repeated or unsupported value. Review this setting in the Hub.');
          old = value;
          spelling = line.slice(0,eq).trim();
        }
        if (old !== edit.value) rows.push({key:spelling, value:edit.value, old});
      }
      review.replaceChildren();
      if (!rows.length) return add(review, 'p', 'These settings already match.');
      const target = cards.get(key).serverName + ' · ' + (file === 'game' ? 'Game.ini' : 'GameUserSettings.ini');
      add(review, 'strong', target);
      for (const row of rows) add(review, 'p', row.key + ' · ' + (row.old ?? 'Unset') + ' → ' + row.value);
      button(review, 'Apply reviewed changes', async () => {
        if (watchOnly || !confirm(target + '\nApply these changes? Running servers may need a restart.')) return;
        checkTarget();
        if (validate) {
          const latest = await read(review, path + '?file=' + file, undefined, true);
          if (latest.hostId !== host.hostId || latest.profileId !== key || latest.file?.revision !== current.revision)
            throw Error('Settings changed. Reload the breeding rates and compare again.');
          await validate(latest.file, latest.hostId);
          checkTarget();
        }
        const requestId = Array.from(crypto.getRandomValues(new Uint8Array(16)), n => n.toString(16).padStart(2, '0')).join('');
        await read(review, path, {hostId:host.hostId, requestId, file, baseRevision:current.revision,
          edits:rows.map(({key,value}) => ({section,key,value}))}, true);
        review.textContent = 'Changes submitted. Refresh to check the next launch.';
      });
    });
  }
  function reviewMods(root, source, target) {
    if (watchOnly) return;
    const from = cards.get(source), to = cards.get(target);
    const valid = () => !watchOnly && cards.get(source) === from && cards.get(target) === to;
    const panel = add(root, 'div', '');
    const path = 'profiles/' + encodeURIComponent(source) + '/mods';
    const label = from.serverName + ' → ' + to.serverName;
    for (const replace of [false, true]) {
      const action = replace ? 'Replace' : 'Merge';
      button(panel, 'Review ' + action.toLowerCase() + ' of configured mods', async () => {
        if (!valid()) throw Error('Access changed. Compare again.');
        const current = await read(panel, path, undefined, true);
        if (!valid() || current.profileId !== source || !current.hostId || !current.revision)
          throw Error('Source changed. Compare again.');
        const options = {hostId:current.hostId, targetProfileId:target, replace,
          includePassive:true, includeDisabled:true, includeDev:true};
        const plan = await read(panel, path + '/copy', {...options, preview:true}, true);
        if (!valid() || !plan.preview || plan.sourceProfileId !== source || plan.targetProfileId !== target ||
            plan.sourceRevision !== current.revision || !plan.copyRevision || !plan.targetRevision)
          throw Error('Mod selection changed. Compare again.');
        panel.replaceChildren();
        add(panel, 'strong', action + ' · ' + label);
        add(panel, 'p', 'Configured mods, including disabled entries. Event overrides may change the next launch.');
        for (const group of ['added','kept','removed','skipped']) {
          const items = plan[group].map(m => showMods([m]) + (m.disabled ? ' disabled' : ''));
          add(panel, 'p', group + ' · ' + (items.join(', ') || 'None'));
        }
        if (!plan.wouldChange) return add(panel, 'p', 'Nothing would change.');
        if (plan.targetRunning) add(panel, 'p', 'The target is running. A restart may be required.');
        button(panel, 'Apply reviewed mod changes', async () => {
          if (!valid() || !confirm(label + '\n' + action + ' the reviewed mod list?')) return;
          const requestId = Array.from(crypto.getRandomValues(new Uint8Array(16)), n => n.toString(16).padStart(2, '0')).join('');
          await read(panel, path + '/copy', {...options, requestId, baseRevision:plan.targetRevision,
            copyRevision:plan.copyRevision}, true);
          panel.textContent = 'Mod changes submitted. Compare again to check the next launch.';
        });
      });
    }
  }

  async function compare(key, root) {
    const choose = add(root, 'select', '');
    choose.setAttribute('aria-label', 'Compare with server');
    for (const [other, entry] of cards) {
      if (other !== key) add(choose, 'option', entry.serverName).value = other;
    }
    if (!choose.options.length) { add(root, 'p', 'Add another server to compare.'); return; }
    const result = document.createElement('div');
    button(root, 'Compare next launch', async () => {
      const other = choose.value;
      const request = document.createElement('div');
      result.replaceChildren(request);
      const names = new Map();
      const rows = await Promise.all([key, other].map(async item => {
        const data = await read(request, profile(item, 'startup'));
        if (data.id !== item) throw Error('Server changed.');
        const row = new Map([['Mod load order', showMods(data.nextMods)]]);
        for (const file of ['game', 'gus']) {
          const ini = await read(request, profile(item, 'settings?file=' + file));
          if (ini.id !== item) throw Error('Server changed.');
          let section = '';
          for (const line of ini.lines) {
            if (line.trim().startsWith('[')) { section = line.trim().toLowerCase(); continue; }
            if (section !== (file === 'game' ? '[/script/shootergame.shootergamemode]' : '[serversettings]')) continue;
            const match = /^\s*([a-z][a-z0-9]*(?:multiplier|scale)|difficultyoffset|overrideofficialdifficulty|serverpve|allowflyercarrypve)\s*=\s*(.*)$/i.exec(line);
            if (!match) continue;
            const field = file + ' ' + section + ' ' + match[1].toLowerCase();
            if (item === key) names.set(field, match[1]);
            const value = match[2].trim();
            row.set(field, row.has(field) || !/^(?:-?\d+(?:\.\d+)?|true|false)$/i.test(value) ? null : value);
          }
        }
        return row;
      }));
      if (!selected(request) || choose.value !== other || !cards.has(other)) return;
      add(request, 'p', 'Selected numeric rates, rules and mods · ' + cards.get(key).serverName + ' → ' + cards.get(other).serverName);
      let count = 0;
      for (const field of new Set([...rows[0].keys(), ...rows[1].keys()])) {
        if (rows.some(row => row.get(field) === null)) {
          add(request, 'p', field + ' · Repeated or unsupported value. Review in the Hub.');
          count++;
          continue;
        }
        const [a,b] = rows.map(row => row.get(field) ?? 'Unset');
        if (a !== b) {
          add(request, 'p', field + ' · ' + a + ' → ' + b);
          if (field === 'Mod load order') reviewMods(request, key, other);
          else if (a !== 'Unset') {
            const file = field.split(' ')[0];
            const header = file === 'game' ? '/Script/ShooterGame.ShooterGameMode' : 'ServerSettings';
            reviewRates(request, other, file, header, [{key:names.get(field), value:a}]);
          }
          count++;
        }
      }
      if (!count) add(request, 'p', 'No differences in the selected fields.');
    });
    choose.onchange = () => result.replaceChildren();
    root.append(result);
  }

  function players(key, root) {
    if (watchOnly) return add(root, 'p', 'Cross-server search requires host API access. A Watch only key cannot use this tool.');
    const search = add(root, 'input', '');
    search.placeholder = 'Name or EOS ID';
    search.setAttribute('aria-label', 'Find a player across servers');
    const result = document.createElement('div');
    search.oninput = () => result.replaceChildren();
    button(root, 'Search players', async () => {
      const term = search.value.trim().toLowerCase();
      if (!term) return;
      const list = document.createElement('div');
      result.replaceChildren(list);
      const status = add(list, 'p', 'Searching…');
      const accounts = new Map(), valid = id => /^[\da-f]{32}$/i.test(id);
      let skipped = 0, incomplete = 0, hostId, unverified = 0;
      const scope = [...cards];
      for (const [endpoint, entry] of scope) {
        if (!selected(list)) return;
        const running = entry.snapshot.state === 'Running';
        if (['Starting','Stopping'].includes(entry.snapshot.state)) incomplete++;
        const base = 'profiles/' + encodeURIComponent(endpoint) + '/players';
        for (const live of running ? [false, true] : [false]) {
          try {
            const data = await read(list, base + (live ? '' : '/history'), undefined, true);
            if (data.profileId !== endpoint || !data.hostId || (hostId && hostId !== data.hostId) ||
                !Array.isArray(data.players) || cards.get(endpoint) !== entry) {
              list.replaceChildren();
              return add(list, 'p', 'The host or server list changed. Search again.');
            }
            hostId = data.hostId;
            const uncertain = live && (data.partial !== false || String(data.state).toLowerCase() !== 'running');
            if (uncertain) incomplete++;
            for (const p of data.players) {
              const id = valid(p.id) ? p.id.toLowerCase() : '#' + (++unverified);
              if (!accounts.has(id)) accounts.set(id, {id, sightings:[], rank:4});
              const account = accounts.get(id);
              const names = [p.name,p.profile].filter(Boolean).map(t => t.toLowerCase());
              account.rank = Math.min(account.rank, id === term ? 0 : names.includes(term) ? 1 :
                names.some(n => n.startsWith(term)) ? 2 : names.some(n => n.includes(term)) ||
                (valid(id) && id.includes(term)) ? 3 : 4);
              account.sightings.push({endpoint, entry, p, live, uncertain});
            }
          } catch (e) {
            if (!selected(list)) return;
            if (watchOnly || listStale || [401,403,404].includes(e.status)) {
              list.replaceChildren();
              return add(list, 'p', listStale ? 'Refresh the server list first.' : 'Access changed. Check host permissions and search again.');
            }
            if (live) incomplete++; else skipped++;
          }
        }
      }
      if (!selected(list)) return;
      const matches = [...accounts.values()].filter(a => a.rank < 4).sort((a,b) => a.rank-b.rank);
      const page = add(list, 'div', '');
      function render(start) {
        if (scope.length !== cards.size || scope.some(([key, entry]) => cards.get(key) !== entry)) {
          list.replaceChildren();
          return add(list, 'p', 'The server list changed. Search again.');
        }
        const end = Math.min(matches.length, start + 50);
        status.textContent = 'Showing ' + (end ? start + 1 : 0) + ' to ' + end + ' of ' + matches.length +
          ' · ' + skipped + ' histories unavailable · ' + incomplete + ' incomplete live rosters.';
        page.replaceChildren();
        for (const {id, sightings} of matches.slice(start,end)) {
          const row = add(page, 'div', '');
          const online = sightings.some(s => s.live && !s.uncertain);
          add(row, 'strong', (valid(id) ? id : 'Unverified identity') + ' · ' +
            (online ? 'Online' : incomplete ? 'Status unconfirmed' : 'No live sighting'));
          for (const {entry,p,live,uncertain} of sightings)
            add(row, 'p', [entry.serverName, p.name, p.profile, uncertain ? 'Incomplete roster' : live ? 'Live roster' : p.lastSeen].filter(Boolean).join(' · '));
          if (valid(id)) {
            const report = document.createElement('div');
            const options = add(row, 'details', '');
            add(options, 'summary', 'Transfer details (optional)');
            let source, destination, incident, cluster;
            options.ontoggle = () => {
              if (!options.open || source) return;
              function field(label, tag, type) {
                const control = add(add(options, 'label', label + ' '), tag, '');
                if (type) control.type = type;
                control.oninput = () => report.replaceChildren();
                return control;
              }
              function serverChoice(label, initial) {
                const select = field(label, 'select');
                add(select, 'option', 'Any server').value = '';
                for (const [key, entry] of scope) add(select, 'option', entry.serverName).value = key;
                select.value = initial;
                return select;
              }
              source = serverChoice('Expected source', sightings[0].endpoint);
              destination = serverChoice('Expected destination', '');
              incident = field('Transfer time on this device', 'input', 'datetime-local');
              cluster = field('Search the selected cluster when available', 'input', 'checkbox');
            };
            button(row, 'Find survivor', async () => {
              report.replaceChildren();
              const changed = () => scope.length !== cards.size || scope.some(([key, entry]) => cards.get(key) !== entry);
              if (changed()) throw Error('Server list changed. Search again.');
              const request = {hostId, eosId:id, scope:cluster?.checked ? 'cluster' : 'all'};
              const from = source ? source.value : sightings[0].endpoint;
              if (from) request.sourceProfileId = from;
              if (destination?.value) request.destinationProfileId = destination.value;
              if (cluster?.checked && !from && !destination.value) throw Error('Select a source or destination to identify the cluster.');
              if (incident?.validity?.badInput) throw Error('Enter a valid local transfer time.');
              if (incident?.value) {
                const time = new Date(incident.value);
                if (!Number.isFinite(time.getTime())) throw Error('Enter a valid local transfer time.');
                request.incidentTimeUtc = time.toISOString();
              }
              const pending = add(report, 'p', 'Checking survivor records…');
              let response;
              try { response = await read(pending, 'players/investigate', request, true); }
              catch (error) {
                if (!selected(pending)) return;
                report.replaceChildren();
                throw error;
              }
              report.replaceChildren();
              if (changed()) throw Error('Server list changed. Search again.');
              if (response.hostId !== hostId || response.eosId.toLowerCase() !== id) throw Error('Identity changed.');
              add(report, 'strong', 'Read-only investigation · ' + response.profilesChecked + ' servers · ' + response.archivesInspected + ' archives');
              if (response.truncated || response.timedOut || response.unreadableArchives)
                add(report, 'p', 'Results are incomplete. Resolve the issues and rescan before recovery.');
              if (response.readiness.blocked && !response.readiness.blockers.length)
                add(report, 'p', 'Recovery blocked. Review in the Hub.');
              for (const blocker of response.readiness.blockers) add(report, 'p', typeof blocker === 'string' ? blocker :
                [blocker.title,blocker.detail].filter(Boolean).join(' · ') || 'Recovery blocked. Review in the Hub.');
              for (const issue of response.issues || []) add(report, 'p', [issue.scope,issue.detail].filter(Boolean).join(' · '));
              for (const copy of response.candidates || []) add(report, 'p', [copy.serverName,copy.archiveName,copy.timestampUtc,
                copy.selectionReason,copy.progressNote].filter(Boolean).join(' · '));
              if (response.uncertainLeads?.length) {
                const leads = add(report, 'details', '');
                add(leads, 'summary', 'Unverified leads (' + response.uncertainLeads.length + ')');
                for (const item of response.uncertainLeads) add(leads, 'p', [item.serverName,item.archiveName,item.timestampUtc,item.reason].filter(Boolean).join(' · '));
              }
              for (const event of response.timeline) add(report, 'p', [event.timestampUtc, event.serverName, event.summary, event.detail].filter(Boolean).join(' · '));
            });
            row.append(report);
          }
        }
        if (start) button(page, 'Previous', () => render(start-50));
        if (end < matches.length) button(page, 'Next', () => render(end));
      }
      render(0);
    });
    root.append(result);
  }
  for (const [label, show] of [['Startup and mods', startup], ['Compare', compare], ['Find player', players],
    ['Test backup', showRecovery], ['Calendar and guide', showCalendar], ['Breeding', showBreeding]]) {
    button(buttons, label, async () => {
      const root = document.createElement('div');
      output.replaceChildren(root);
      await show(id, root, reviewRates);
    });
  }
  box.ontoggle = () => { if (!box.open) output.replaceChildren(); };
  return box;
}
