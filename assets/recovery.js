// This view tests an existing ZIP on the Hub. No upload, remote path or password input.
function showRecovery(id, root) {
  const session = epoch;
  const listPath = 'servers/' + encodeURIComponent(id) + '/backups';
  const description = document.createElement('p');
  description.textContent = 'Check an unencrypted world ZIP on the host. Nothing is restored and the server keeps running.';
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
    if (watchOnly || listStale) {
      status.textContent = watchOnly || 'Wait for the server list to refresh and try again.';
      return;
    }
    const path = listPath + '/' + encodeURIComponent(select.value) + '/test';
    busy(true);
    status.textContent = 'Requesting backup test…';
    let job = '';
    let cancelWanted = false;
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
        if (watchOnly || Date.now() >= until) {
          status.textContent = watchOnly || 'No final test result received. Refresh and try again later.';
          return;
        }
        // Never replay a start after a lost response. Poll only the returned job ID.
        const query = job ? (cancelWanted ? '?cancel=' : '?job=') + job : '';
        cancelWanted = false;
        const result = await request(path + query, true);
        if (!current() || !result) return;
        if (result.id !== id || !/^[a-f0-9]{16}$/i.test(result.jobId) ||
            (job && result.jobId !== job) || (!job && result.status !== 'started')) {
          status.textContent = 'The response did not match this test. Refresh the backup list.';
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
      if (current()) {
        cancel.hidden = true;
        cancel.onclick = null;
        busy(false);
      }
    }
  };
  return load();
}
