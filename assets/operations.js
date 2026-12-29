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
  buttons.className = 'ranges';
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
    const timeout = setTimeout(() => controller.abort(), path.endsWith("/backups/download") ? 60000 : FETCH_LIMIT);
    try {
      const r = await api(path, controller.signal, body, host);
      if (!selected(root)) throw Error('Selection changed.');
      if (r.status === 401) { signOut('Access refused. Connect again.'); throw Error('Session ended.'); }
      if (r.status === 409 && path.endsWith('/backups/download')) throw Error('The archive changed or the selection expired. Refresh and choose it again.');
      if (r.status === 409) throw Error(path.includes('/backups/restore/')
        ? 'Something changed since the check. Test the backup and check again.'
        : 'Settings changed. Refresh and review again before applying.');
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
        for (const [index, note] of report.notes.entries()) {
          const finding = report.findings?.[index];
          const severity = finding?.message === note ? finding.severity : '';
          const prefix = severity === 'problem' ? 'Problem · ' : severity === 'warning' ? 'Warning · ' : '';
          add(notes, prefix ? 'strong' : 'p', prefix + note);
        }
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
      if ('installationRevision' in host && !/^[0-9a-f]{64}$/.test(host.installationRevision))
        throw Error('The host could not identify this installation. Check the server folder before editing.');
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
          if (latest.hostId !== host.hostId || latest.profileId !== key || latest.file?.revision !== current.revision ||
              latest.installationRevision !== host.installationRevision)
            throw Error('Settings changed. Reload the breeding rates and compare again.');
          await validate(latest.file, latest.hostId);
          checkTarget();
        }
        const requestId = Array.from(crypto.getRandomValues(new Uint8Array(16)), n => n.toString(16).padStart(2, '0')).join('');
        await read(review, path, {hostId:host.hostId, requestId, file, baseRevision:current.revision,
          installationRevision:host.installationRevision,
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

  // A shared review is an explicit host operation. It never sends a whole INI or a private exception list.
  function sharing(root, key, other, rows, mods, valid) {
    const allowed = () => !watchOnly || operatorStandards;
    if (!allowed()) return;
    const panel = add(root, 'div', '');
    const path = 'profiles/' + encodeURIComponent(key) + '/standard';
    const check = () => {
      if (!valid() || !allowed() || !selected(panel)) throw Error('The comparison changed. Compare again.');
    };
    const current = mods.map(list => Array.isArray(list) && list.every(m => Number.isSafeInteger(m.id) && m.id > 0)
      ? list.map(m => ({id:m.id,passive:!!m.passive,dev:!!m.dev})) : null);
    button(panel, 'Review shared cluster standard', async () => {
      check();
      const data = await read(panel, path, undefined, true);
      check();
      if (data.profileId !== key || !data.hostId || !/^[a-f0-9]{64}$/.test(data.revision) || !Number.isSafeInteger(data.version))
        throw Error('Unavailable standard. Compare again.');
      panel.replaceChildren();
      if (!Array.isArray(data.members) || ![key,other].every(id => data.members.includes(id))) {
        add(panel,'p','Choose two servers in the same cluster folder to review shared differences.');
        return;
      }
      const catalogue = new Map(data.catalogue.map(([file,section,name,kind]) => [
        (file === 0 ? 'game' : 'gus') + ' [' + section + '] ' + name, kind]));
      function scalar(field, raw) {
        if (raw == null) return null;
        const kind = catalogue.get(field);
        if (kind === 'bool') return /^(true|1|yes)$/i.test(raw) ? 'True' : /^(false|0|no)$/i.test(raw) ? 'False' : null;
        if (kind !== 'float' && kind !== 'int') return null;
        if (kind === 'int' && (!/^-?\d+$/.test(raw) || !Number.isSafeInteger(Number(raw)))) return null;
        const value = Number(raw);
        if (!Number.isFinite(value) || /e/i.test(String(value))) return null;
        return Object.is(value,-0) ? '-0' : String(value);
      }
      const fields = [], differences = [];
      for (const [field, raw] of rows[0]) {
        const a = scalar(field,raw);
        if (a == null) continue;
        const [file, section, name] = field.split(' ');
        const k = {file:file === 'game' ? 0 : 1, section:section.slice(1,-1), name};
        fields.push([k,a]);
        const b = scalar(field,rows[1].get(field));
        if (b != null && a !== b) differences.push({reference:key,target:other,key:k,values:[[a],[b]]});
      }
      add(panel, 'strong', 'Shared cluster standard · version ' + data.version);
      if (!data.standard) add(panel, 'p', 'No shared standard for this cluster.');
      for (const [k,v] of data.standard?.fields ?? []) {
        const field = (k.file === 0 ? 'game' : 'gus') + ' [' + k.section + '] ' + k.name;
        add(panel, 'p', k.name + ' · standard ' + v + ' · reference ' + (rows[0].get(field) ?? 'Unknown') +
          ' · target ' + (rows[1].get(field) ?? 'Unknown'));
      }
      if (data.standard?.mods) add(panel, 'p', 'Standard mod order · ' + showMods(data.standard.mods));
      const accepted = [];
      const describe = (kind,e) => (kind === 'Mods' ? e.values.map(showMods).join(' → ') :
        e.key.name + ' ' + e.values[0][0] + ' → ' + e.values[1][0]);
      if (current.every(Boolean) && showMods(current[0]) !== showMods(current[1]))
        differences.push({reference:key,target:other,values:current});
      for (const [kind,list] of [['Setting',data.settingExceptions],['Mods',data.modExceptions]]) {
        for (const stored of list ?? []) {
          const reverse = stored.reference === other && stored.target === key;
          if (!reverse && !(stored.reference === key && stored.target === other)) continue;
          const e = reverse ? {...stored,values:[...stored.values].reverse()} : stored;
          const at = differences.findIndex(d => (kind === 'Mods' ? !d.key &&
            d.values.every((mods,i) => showMods(mods) === showMods(e.values[i])) :
            d.key && ['file','section','name'].every(k => d.key[k] === e.key[k]) &&
            JSON.stringify(d.values) === JSON.stringify(e.values)));
          const label = describe(kind,e);
          add(panel,'p',(at < 0 ? 'Saved exception (values changed or unavailable) · ' : 'Accepted difference · ') + label);
          if (at >= 0) differences.splice(at,1);
          accepted.push([kind,stored,label]);
        }
      }
      if (data.writable !== true) { add(panel,'p','Read only. Sharing requires control of this cluster.'); return; }
      const approval = document.createElement('div');
      let saving = false;
      function propose(label, action, payload, detail) {
        button(panel, label, () => {
          check();
          if (saving) return;
          approval.replaceChildren();
          add(approval, 'p', detail + ' This changes the shared review for other operators. No settings are written.');
          button(approval, 'Cancel', () => { if (!saving) approval.replaceChildren(); });
          button(approval, 'Confirm sharing', async () => {
            check();
            const requestId = Array.from(crypto.getRandomValues(new Uint8Array(16)), n => n.toString(16).padStart(2,'0')).join('');
            if (saving) return;
            saving = true;
            let saved;
            try {
              saved = await read(approval,path,{hostId:data.hostId,requestId,baseRevision:data.revision,action,...payload},true);
            } catch (err) {
              if (selected(panel)) {
                panel.replaceChildren();
                add(panel,'p',err.message + ' Compare again to reload the shared review.');
              }
              return;
            }
            check();
            panel.replaceChildren();
            if (saved.hostId !== data.hostId || saved.profileId !== key || saved.version !== data.version+1) {
              add(panel,'p','Shared result unconfirmed. Compare again.');
              return;
            }
            add(panel,'p','Shared version ' + saved.version + ' saved. Compare again to refresh.');
          });
        });
      }
      if (fields.length || current[0]) propose('Publish reference as standard', 'publish', {standard:{fields,mods:current[0]}},
        'Replace the standard and clear shared exceptions with these reference values · ' +
        fields.map(([k,v]) => k.name + '=' + v).join(', ') + (current[0] ? ' · Mods ' + showMods(current[0]) : ''));
      for (const [kind,exception,label] of accepted)
        propose('Reopen shared difference · ' + label,'forget' + kind,{exception},'Reopen ' + label + '.');
      for (const exception of differences) {
        const kind = exception.key ? 'Setting' : 'Mods';
        const label = describe(kind,exception);
        propose('Share accepted difference · ' + label,'accept' + kind,{exception},'Accept ' + label + '.');
      }
      panel.append(approval);
    });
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
      const names = new Map(), mods = [];
      const source = cards.get(key), target = cards.get(other);
      const valid = () => choose.value === other && !!target && cards.get(key) === source && cards.get(other) === target;
      const rows = await Promise.all([key, other].map(async (item, index) => {
        const data = await read(request, profile(item, 'startup'));
        if (data.id !== item) throw Error('Server changed.');
        mods[index] = data.nextMods;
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
      if (!selected(request) || !valid()) return;
      sharing(request, key, other, rows, mods, valid);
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

  const local = utc => Number.isFinite(Date.parse(utc)) ? new Date(utc).toLocaleString() : utc;
  function reviewSurvivor(root, copy, hostId, eos, incident, changed, rescan) {
    const endpoint = copy.profileId, target = cards.get(endpoint);
    const valid = () => !watchOnly && !changed() && cards.get(endpoint) === target &&
      selected(root) && !listStale && target.snapshot.state === 'Stopped';
    if (!target || !valid() || !/^[0-9a-f]{64}$/.test(copy.recoveryRevision) ||
        copy.entryName?.toLowerCase() !== eos + '.arkprofile' || !/^[0-9a-f]{8}$/.test(copy.profileCrc32)) return;
    const panel = add(root, 'div', '');
    const path = 'profiles/' + encodeURIComponent(endpoint) + '/backups/restore/';
    button(panel, 'Review and restore', async () => {
      if (!valid()) throw Error('Server state changed. Check again.');
      const reply = await read(panel, path + 'preview', {hostId, scope:'survivor', backupFileName:copy.archiveName,
        file:copy.entryName, recoveryRevision:copy.recoveryRevision}, true);
      const plan = reply.plan, t = plan?.targets;
      if (!valid() || reply.hostId !== hostId || plan?.host !== hostId || !plan.id ||
          plan.operation !== 'backup_restore' || t?.scope !== 'survivor' || t.profileId !== endpoint ||
          t.map !== copy.map || t.ownerEndpoint !== endpoint || t.backupFileName !== copy.archiveName ||
          t.file !== copy.entryName || t.profileCrc32 !== copy.profileCrc32 || t.recoveryRevision !== copy.recoveryRevision ||
          t.allowOtherOwner !== false || t.matchedFiles?.length !== 1 || t.matchedFiles[0] !== copy.entryName ||
          typeof t.replacesProfile !== 'boolean') throw Error('Recovery details changed. Check again.');
      panel.replaceChildren();
      const question = 'Restore this player on ' + target.serverName + '?';
      add(panel, 'strong', question);
      const from = copy.timestampUtc ? 'Backup from ' + local(copy.timestampUtc) + '. ' : '';
      add(panel, 'p', from + 'Anything the player did after that backup is not in it.');
      if (incident) add(panel, 'p', 'Transfer at ' + local(incident));
      add(panel, 'p', t.replacesProfile ? 'The character this player has on this server now is replaced.' :
        'This player has no character on this server now. The one in the backup is put back.');
      add(panel, 'p', "You can undo this restore afterwards. An earlier restore on this server can't be undone any more.");
      add(panel, 'p', 'Other players, tribes and transfers stay as they are. Keep every server in this cluster stopped until it is done.');
      const details = document.createElement('details');
      add(details, 'summary', 'Details');
      add(details, 'p', 'Backup file ' + t.backupFileName);
      add(details, 'p', 'Player file ' + t.file + ', checksum ' + t.profileCrc32);
      // The lines above already say what this one says with file names.
      for (const warning of plan.warnings) add(/^(Replace|Create) only /.test(warning) ? details : panel, 'p', warning);
      panel.append(details);
      button(panel, 'Cancel', () => root.replaceChildren());
      button(panel, 'Restore this player', async () => {
        if (!valid()) throw Error('Server state changed. Check again.');
        if (!confirm(question)) return;
        const requestId = Array.from(crypto.getRandomValues(new Uint8Array(16)), n => n.toString(16).padStart(2, '0')).join('');
        root.replaceChildren();
        const status = add(root, 'p', 'Asking the server PC to restore the player…');
        try {
          const job = await read(status, path + 'execute', {hostId, requestId, planId:plan.id}, true);
          if (job.hostId !== hostId || !job.jobId || changed()) throw Error('Host or server changed.');
          status.textContent = 'The server PC is restoring the player. How it ended will show here.';
          for (let i = 0; i < 60; ++i) {
            if (i) await new Promise(resolve => setTimeout(resolve, 2000));
            if (!selected(status) || watchOnly || changed()) return;
            const result = await read(status, 'jobs/' + encodeURIComponent(job.jobId), undefined, true);
            const current = result.job;
            if (changed() || result.hostId !== hostId || current?.hostId !== hostId || current.id !== job.jobId)
              throw Error('The server PC answered about something else.');
            if (current.state === 'succeeded') {
              status.textContent = 'The player was restored. Checking again…';
              await rescan();
              return;
            }
            if (current.state === 'failed' || current.state === 'cancelled') {
              status.textContent = 'The player was not restored. Look at this server in the Hub to see why.';
              return;
            }
            if (current.state !== 'accepted' && current.state !== 'running') break;
          }
          status.textContent = 'It is not known whether the player was restored. Look at this server in the Hub before trying again.';
        } catch (e) {
          if (selected(status)) status.textContent = (e instanceof Error ? e.message : 'The server PC did not answer.') +
            ' Look at this server in the Hub before trying again.';
        }
      });
    });
  }
  function players(key, root) {
    if (watchOnly) return add(root, 'p', 'Cross-server search requires host API access. A Watch only key cannot use this tool.');
    const search = add(root, 'input', '');
    search.placeholder = 'Name or EOS ID';
    search.setAttribute('aria-label', 'Find a player across servers');
    const result = document.createElement('div');
    search.oninput = () => result.replaceChildren();
    button(root, 'Search', async () => {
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
      const servers = n => n === 1 ? '1 server' : n + ' servers';
      function render(start) {
        if (scope.length !== cards.size || scope.some(([key, entry]) => cards.get(key) !== entry)) {
          list.replaceChildren();
          return add(list, 'p', 'The server list changed. Search again.');
        }
        const end = Math.min(matches.length, start + 50);
        status.textContent = 'Showing ' + (end ? start + 1 : 0) + ' to ' + end + ' of ' + matches.length +
          '.' + (skipped ? ' The player history of ' + servers(skipped) + ' could not be read.' : '') +
          (incomplete ? ' Who is online is not fully known on ' + servers(incomplete) + '.' : '');
        page.replaceChildren();
        for (const {id, sightings} of matches.slice(start,end)) {
          const row = add(page, 'div', '');
          const online = sightings.some(s => s.live && !s.uncertain);
          add(row, 'strong', (valid(id) ? id : 'ID not known') + ' · ' +
            (online ? 'Online' : incomplete ? 'Not known if online' : 'Not online'));
          for (const {entry,p,live,uncertain} of sightings)
            add(row, 'p', [entry.serverName, p.name, p.profile, uncertain ? 'Player list incomplete' : live ? 'Online now' :
              p.lastSeen && 'Last seen ' + local(p.lastSeen)].filter(Boolean).join(' · '));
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
              source = serverChoice('Came from', sightings[0].endpoint);
              destination = serverChoice('Went to', '');
              incident = field('Transfer time on this device', 'input', 'datetime-local');
              cluster = field('Search the selected cluster when available', 'input', 'checkbox');
            };
            async function scan(afterRestore = false) {
              report.replaceChildren();
              const changed = () => scope.length !== cards.size || scope.some(([key, entry]) => cards.get(key) !== entry);
              if (changed()) throw Error('Server list changed. Search again.');
              const request = {hostId, eosId:id, scope:cluster?.checked ? 'cluster' : 'all'};
              const from = source ? source.value : sightings[0].endpoint;
              if (from) request.sourceProfileId = from;
              if (destination?.value) request.destinationProfileId = destination.value;
              if (cluster?.checked && !from && !destination.value) throw Error('Choose Came from or Went to first, so the cluster is known.');
              if (incident?.validity?.badInput) throw Error('Enter a valid local transfer time.');
              if (incident?.value) {
                const time = new Date(incident.value);
                if (!Number.isFinite(time.getTime())) throw Error('Enter a valid local transfer time.');
                request.incidentTimeUtc = time.toISOString();
              }
              const pending = add(report, 'p', 'Checking saves, cluster transfers and backups…');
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
              if (afterRestore) add(report, 'p', 'The player was restored. Look over this new check, then check the player in game before you open the cluster.');
              add(report, 'strong', 'Checked ' + response.profilesChecked + ' servers · ' + response.archivesInspected + ' backups. No files were changed.');
              if (response.truncated || response.timedOut || response.unreadableArchives)
                add(report, 'p', 'Results are incomplete. Fix what is listed and check again before restoring.');
              if (response.readiness.blocked && !response.readiness.blockers.length)
                add(report, 'p', 'Not ready to restore. See why in the Hub.');
              for (const blocker of response.readiness.blockers) add(report, 'p', typeof blocker === 'string' ? blocker :
                [blocker.title,blocker.detail].filter(Boolean).join(' · ') || 'Not ready to restore. See why in the Hub.');
              for (const issue of response.issues || []) add(report, 'p', [issue.scope,issue.detail].filter(Boolean).join(' · '));
              for (const copy of response.candidates || []) {
                add(report, 'p', [copy.serverName,copy.archiveName,local(copy.timestampUtc),
                  copy.selectionReason,copy.progressNote].filter(Boolean).join(' · '));
                if (response.readiness.blocked === false && !response.readiness.blockers.length &&
                    !response.truncated && !response.timedOut && !response.unreadableArchives &&
                    copy.source === 'world_backup') {
                  if (afterRestore) continue;
                  if (copy.recoveryRevision) reviewSurvivor(report, copy, hostId, id, request.incidentTimeUtc, changed, async () => {
                    try { await scan(true); }
                    catch {
                      if (selected(report)) add(report, 'p', 'The player was restored but the check after it failed. Search again before making any changes.');
                    }
                  });
                  else if ('recoveryRevision' in copy) add(report, 'p', 'To restore from here, stop the cluster, clear transfer blockers, test this backup on the server PC and check again within five minutes. You need recovery access on every affected map.');
                }
              }
              if (response.uncertainLeads?.length) {
                const leads = add(report, 'details', '');
                add(leads, 'summary', 'Unverified leads (' + response.uncertainLeads.length + ')');
                for (const item of response.uncertainLeads) add(leads, 'p', [item.serverName,item.archiveName,local(item.timestampUtc),item.reason].filter(Boolean).join(' · '));
              }
              for (const event of response.timeline) add(report, 'p', [local(event.timestampUtc), event.serverName, event.summary, event.detail].filter(Boolean).join(' · '));
            }
            button(row, 'Check and restore', () => scan());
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
  for (const [label, show] of [['Startup and mods', startup], ['Compare', compare], ['Find a player', players],
    ['Test backup', showRecovery], ['Calendar and guide', showCalendar], ['Breeding', showBreeding]]) {
    button(buttons, label, async () => {
      const root = document.createElement('div');
      output.replaceChildren(root);
      await show(id, root, reviewRates);
    });
  }
  const download = button(buttons, 'Download backup', async () => {
    if (!backupDownload) return;
    const root = document.createElement('div');
    output.replaceChildren(root);
    await showBackupDownload(id, root, read, selected);
  });
  box.ontoggle = () => {
    download.hidden = !backupDownload;
    if (!box.open) output.replaceChildren();
  };
  return box;
}
