// Stream into the browser's unpublished writable file. Using a Blob would put a
// whole world save in memory. Never offer an unverified or cross-profile ZIP.
async function showBackupDownload(id, root, read, selected) {
  const status = document.createElement('p');
  status.setAttribute('role', 'status');
  root.append(status);
  if (!window.showSaveFilePicker || !window.crypto?.subtle) {
    status.textContent = 'This browser cannot stream a private ZIP to disk. Use the connected desktop or ark-server-hubctl backup download.';
    return;
  }
  const path = 'profiles/' + encodeURIComponent(id) + '/backups';
  status.textContent = 'Looking up eligible archives…';
  const list = await read(root, path, undefined, true);
  const allowed = () => selected(root) && !listStale && backupDownload;
  if (!allowed() || !list?.hostId || list.profileId !== id || list.backupGrants?.download !== true || !Array.isArray(list.backups)) {
    status.textContent = 'No download access for this server.';
    return;
  }
  const ticketOK = t => typeof t === 'string' && /^\d+\.[a-f0-9]{64}$/.test(t);
  const rows = list.backups.filter(r => r?.verified === true && r.incomplete === false && r.owner === 'this_server' &&
    r.ownerEndpoint === id && r.fileName && Number.isSafeInteger(r.sizeBytes) && r.sizeBytes > 0 && ticketOK(r.downloadTicket));
  if (!rows.length) { status.textContent = 'No completed backups owned by this server.'; return; }
  const select = document.createElement('select');
  select.setAttribute('aria-label', 'Host backup to download');
  select.add(new Option('Choose a backup', ''));
  rows.forEach((row, index) => select.add(new Option(row.fileName, String(index))));
  const save = document.createElement('button');
  save.textContent = 'Save ZIP as…';
  save.disabled = true;
  const cancel = document.createElement('button');
  cancel.textContent = 'Cancel download';
  cancel.hidden = true;
  root.append(select, save, cancel);
  status.textContent = 'Backups may contain private settings and player data. Choose a new file in a private folder.';
  select.onchange = () => { save.disabled = !allowed() || !select.value; };
  const hex = bytes => Array.from(bytes, b => b.toString(16).padStart(2,'0')).join('');
  const digest = async bytes => hex(new Uint8Array(await window.crypto.subtle.digest('SHA-256', bytes)));
  save.onclick = async () => {
    if (!allowed() || save.disabled || !select.value) return;
    const row = rows[select.value];
    if (!row) return;
    select.disabled = save.disabled = true;
    cancel.hidden = false;
    let cancelled = false, picking = true, writer;
    cancel.onclick = () => { cancelled = true; status.textContent = 'Cancelling…'; };
    const check = () => {
      if (cancelled || !allowed() || rows[select.value] !== row) throw Error('Download cancelled.');
    };
    try {
      const file = await window.showSaveFilePicker({suggestedName:'world-backup.zip'});
      picking = false;
      check();
      if ((await file.getFile()).size !== 0) throw Error('Choose a new file. Existing backups cannot be replaced.');
      check();
      writer = await file.createWritable();
      let ticket = row.downloadTicket, offset = 0;
      while (offset < row.sizeBytes) {
        check();
        const chunk = await read(root, path + '/download', {hostId:list.hostId, fileName:row.fileName, offset, ticket}, true);
        check();
        if (chunk.hostId !== list.hostId || chunk.profileId !== id || chunk.fileName !== row.fileName ||
            chunk.sizeBytes !== row.sizeBytes || chunk.offset !== offset ||
            chunk.ticketDigest !== await digest(new TextEncoder().encode(JSON.stringify(ticket))) ||
            typeof chunk.data !== 'string' || !chunk.data.length || chunk.data.length > 768*1024 ||
            chunk.data.length%2 || /[^0-9a-f]/.test(chunk.data)) throw Error('Unexpected download receipt.');
        const bytes = new Uint8Array(chunk.data.length/2);
        for (let i=0; i<bytes.length; i++) bytes[i] = parseInt(chunk.data.slice(i*2,i*2+2),16);
        offset += bytes.length;
        if (offset > row.sizeBytes || chunk.sha256 !== await digest(bytes) ||
            (offset === row.sizeBytes ? chunk.nextTicket !== null : !ticketOK(chunk.nextTicket) || chunk.nextTicket === ticket))
          throw Error('Incomplete or mismatched ZIP data.');
        check();
        await writer.write(bytes);
        status.textContent = 'Received ' + offset + ' of ' + row.sizeBytes + ' bytes.';
        ticket = chunk.nextTicket;
      }
      check();
      cancel.hidden = true;
      await writer.close();
      writer = undefined;
      status.textContent = 'Backup saved.';
    } catch (e) {
      if (writer) { try { await writer.abort(); } catch { /* Already closed by the browser. */ } }
      status.textContent = cancelled || (picking && e.name === 'AbortError') ? 'Download cancelled.' :
        e.name === 'AbortError' ? 'Download interrupted. Check the connection and try again.' : e.message;
    } finally {
      cancel.hidden = true;
      select.disabled = save.disabled = !allowed();
    }
  };
}

// This view tests an existing ZIP on the Hub. No upload, remote path or password input.
function showRecovery(id, root) {
  const session = epoch;
  const entry = cards.get(id);
  const listPath = 'servers/' + encodeURIComponent(id) + '/backups';
  const description = document.createElement('p');
  description.textContent = 'Check an unencrypted world ZIP on the server PC. Nothing is restored and the server keeps running.';
  const label = document.createElement('label');
  label.textContent = 'World backup ';
  const select = document.createElement('select');
  select.style.maxWidth = '100%';
  label.append(select);
  const run = document.createElement('button');
  const refresh = document.createElement('button');
  const cancel = document.createElement('button');
  run.type = refresh.type = cancel.type = 'button';
  cancel.textContent = 'Cancel test';
  cancel.hidden = true;
  run.textContent = 'Test backup';
  refresh.textContent = 'Refresh list';
  const status = document.createElement('p');
  status.setAttribute('role', 'status');
  root.replaceChildren(description, label, run, refresh, status, cancel);
  const current = () => epoch === session && root.contains(status) && root.isConnected;
  function busy(value) {
    select.disabled = value || select.options.length < 2;
    refresh.disabled = value;
    run.disabled = value || !select.value || !!watchOnly;
  }
  async function request(path, post) {
    const cut = new AbortController();
    const timeout = setTimeout(() => cut.abort(), FETCH_LIMIT);
    try {
      const response = await api(path, cut.signal, post ? null : undefined);
      if (!current()) return;
      if (response.status === 401) {
        signOut('Access refused. Connect again.');
        return;
      }
      const result = await response.json();
      if (!current()) return;
      if (response.ok) return result;
      const refusal = watchOnlyRefusal(response, result);
      if (refusal) setAccess(refusal);
      status.textContent = refusal || result.message || 'The Hub refused this request.';
    } catch {
      if (current()) status.textContent = post
        ? 'No test result received. A test already sent may still finish.'
        : 'Could not load backups. Refresh the list to retry.';
    } finally {
      clearTimeout(timeout);
    }
  }
  async function load() {
    select.replaceChildren(new Option('Select a backup', ''));
    busy(true);
    status.textContent = 'Loading backups…';
    const list = await request(listPath, false);
    if (!current()) return;
    if (Array.isArray(list)) {
      for (const item of list) {
        if (item?.owner === 'this_server' && typeof item.fileName === 'string' &&
            /_(?:\d{2}\.\d{2}\.\d{4}_\d{2}\.\d{2}\.\d{2}|\d{4}-\d{2}-\d{2}_\d{2}-\d{2}-\d{2})(?:_Manual)?\.zip$/.test(item.fileName)) {
          select.add(new Option(item.fileName, item.fileName));
        }
      }
      status.textContent = watchOnly || (select.options.length > 1
        ? 'Choose a backup tagged for this server.' : 'No completed world ZIPs tagged for this server.');
    } else if (list !== undefined) {
      status.textContent = 'The Hub returned an unexpected backup list.';
    }
    busy(false);
  }
  select.onchange = () => {
    status.textContent = watchOnly || '';
    busy(false);
  };
  refresh.onclick = load;
  run.onclick = async () => {
    if (!current() || run.disabled || !select.value) return;
    if (watchOnly || listStale || !entry || cards.get(id) !== entry) {
      status.textContent = watchOnly || 'Wait for the server list to refresh and try again.';
      return;
    }
    const file = select.value;
    const path = listPath + '/' + encodeURIComponent(file) + '/test';
    const stale = () => watchOnly || listStale || cards.get(id) !== entry || select.value !== file;
    busy(true);
    status.textContent = 'Requesting backup test…';
    let job = '';
    let cancelWanted = false;
    let cancelSent = false;
    let finished = false;
    cancel.disabled = false;
    cancel.onclick = () => {
      if (!current() || !job || watchOnly || cancel.disabled) return;
      cancelWanted = true;
      cancel.disabled = true;
      status.textContent = 'Requesting cancellation…';
    };
    const until = Date.now() + 330000;
    try {
      while (current()) {
        if (stale() || Date.now() >= until) {
          status.textContent = watchOnly || 'No final test result received. Refresh and try again later.';
          return;
        }
        // Never replay a start after a lost response. Poll only the returned job ID.
        const query = job ? (cancelWanted ? '?cancel=' : '?job=') + job : '';
        cancelSent ||= cancelWanted;
        cancelWanted = false;
        const result = await request(path + query, true);
        if (!current() || !result) return;
        if (result.id !== id || typeof result.jobId !== 'string' || !/^[a-f0-9]{16}$/i.test(result.jobId) ||
            (job && result.jobId !== job) || (!job && result.status !== 'started')) {
          status.textContent = 'The response did not match this test. Refresh the backup list.';
          return;
        }
        finished = ['completed', 'failed', 'cancelled'].includes(result.status);
        if (stale()) {
          job = result.jobId;
          status.textContent = 'The selection did not match this test. Refresh the backup list.';
          return;
        }
        if (result.verified !== (result.status === 'completed') ||
            (result.verified && (!Number.isSafeInteger(result.files) || result.files <= 0 ||
              result.files !== result.totalFiles || result.files !== result.checkedFiles))) {
          status.textContent = 'The host returned an incomplete test result. Refresh and test again.';
          return;
        }
        status.textContent = result.message;
        if (result.status === 'completed' && result.verified === true) {
          status.textContent = 'Checked ' + result.files + (result.files === 1 ? ' file. ' : ' files. ') + result.message;
          return;
        }
        if (result.status === 'failed' || result.status === 'cancelled') return;
        if (job && result.status !== 'running' && result.status !== 'cancelling') {
          status.textContent = 'The Hub returned an unexpected test result.';
          return;
        }
        job = result.jobId;
        if (cancelWanted) continue;
        cancel.hidden = false;
        if (result.status === 'cancelling') cancel.disabled = true;
        if (result.totalFiles > 0 && result.status === 'running') {
          status.textContent = 'Checked ' + result.checkedFiles + ' of ' + result.totalFiles +
            ' files · ' + (result.expandedBytes / 1048576).toFixed(1) + ' MiB read';
        }
        await new Promise(resolve => setTimeout(resolve, 1000));
      }
    } finally {
      // Never send a cleanup request to another session or a replacement server.
      if (job && !finished && !cancelSent && epoch === session && !watchOnly && cards.get(id) === entry) {
        const cut = new AbortController();
        const timeout = setTimeout(() => cut.abort(), FETCH_LIMIT);
        try { await api(path + '?cancel=' + job, cut.signal, null); } catch { /* Best effort. */ }
        finally { clearTimeout(timeout); }
      }
      if (current()) {
        cancel.hidden = true;
        cancel.onclick = null;
        busy(false);
      }
    }
  };
  return load();
}
