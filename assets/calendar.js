// Never reinterpret a wall-clock timestamp in the browser's time zone.
function showCalendar(id, root) {
  const connection = epoch;
  const mount = root.parentNode;
  const CONTROL = /[\u0000-\u001f\u007f-\u009f\u00ad\u034f\u061c\u200b-\u200f\u202a-\u202e\u2060-\u206f\ufeff]/g;
  const cleanText = value => String(value ?? '').replace(/[\r\n\t]+/g, ' ').replace(CONTROL, '').trim();
  const escapeMarkdown = value => cleanText(value)
    .replace(/[!"#$%&'()*+,\-.\/:;<=>?[\\\]^_`{|}~]/g, '\\$&')
    .replaceAll('@', '@\u200b');
  const escapeHtml = value => cleanText(value)
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;')
    .replaceAll("'", '&#39;');
  const stampScope = value => {
    const text = cleanText(value);
    const match = /^(\d{4}-\d{2}-\d{2}) \d{2}:\d{2} ([+-]\d{2}:\d{2}|Z)$/.exec(text);
    return match ? [match[1], match[2]] : text;
  };
  const nextLiveChange = d => {
    const rows = Array.isArray(d?.calendar) ? d.calendar : [];
    const row = rows.find(r => r && (r.action === 'Temporary override expires' || r.action === 'Next planned live settings change') && typeof r.at === 'string' && cleanText(r.at));
    return row ? cleanText(row.at) : null;
  };
  function discordChunks(blocks) {
    const out = [];
    let current = '';
    const flush = () => {
      if (current) {
        out.push(current);
        current = '';
      }
    };
    for (const block of blocks) {
      if (!block) continue;
      if (block.length <= 2000) {
        const sep = current ? '\n\n' : '';
        if (current && current.length + sep.length + block.length > 2000) flush();
        current += (current ? '\n\n' : '') + block;
        continue;
      }
      flush();
      const chars = Array.from(block);
      for (let i = 0; i < chars.length; i++) {
        let token = chars[i];
        if (token === '\\' && i + 1 < chars.length) token += chars[++i];
        else if (token === '@' && chars[i + 1] === '\u200b') token += chars[++i];
        if (current && current.length + token.length > 2000) flush();
        current += token;
      }
    }
    flush();
    return out;
  }
  const node = (tag, text, css) => {
    const el = document.createElement(tag);
    if (text !== undefined) el.textContent = text;
    if (css) el.className = css;
    return el;
  };
  const button = (label, onClick) => {
    const b = node('button', label);
    b.type = 'button';
    b.onclick = onClick;
    return b;
  };
  const panel = node('section', undefined, 'history');
  const active = () => epoch === connection && panel.parentNode === root && root.parentNode === mount && root.isConnected !== false;
  const status = node('p');
  status.setAttribute('role', 'status');
  const content = node('div');
  const refresh = button('Refresh calendar', load);
  panel.append(refresh, status, content);
  root.replaceChildren(panel);
  let request;

  function render(data) {
    const calendarRows = (Array.isArray(data.calendar) ? data.calendar : [])
      .filter(r => r && typeof r.at === 'string' && typeof r.action === 'string');
    const dates = node('div', undefined, 'ranges');
    const schedule = node('div');
    const days = [...new Set(calendarRows.map(r => cleanText(r.at).slice(0, 10)).filter(Boolean))];
    function select(day) {
      schedule.replaceChildren();
      for (const row of calendarRows) {
        const at = cleanText(row.at);
        if (!day || at.slice(0, 10) === day) {
          const text = at + ' · ' + cleanText(row.action) + (row.conflict ? ' · Overlaps another restart on this installation' : '');
          schedule.append(node('p', text));
        }
      }
      if (!schedule.children.length) schedule.append(node('p', 'No timed entries for this view.'));
    }
    dates.append(button('All days', () => select()));
    for (const day of days) dates.append(button(day, () => select(day)));
    select();
    content.append(node('h3', 'Seven-day calendar'), node('p', 'Saved host schedules and next known timers. Actual times depend on uptime and pending work.'));
    if (data.partial) content.append(node('p', 'Too many daily restarts to project. Review the schedule on the server PC.'));
    content.append(dates, schedule);

    const hostTime = cleanText(data.hostTime);
    const publicMap = typeof data.map === 'string' ? cleanText(data.map) : '';
    const validRates = (Array.isArray(data.rates) ? data.rates : [])
      .filter(r => r && typeof r.label === 'string' && cleanText(r.label) && typeof r.value === 'number' && Number.isFinite(r.value) && r.value >= 0);
    const validEvents = (Array.isArray(data.events) ? data.events : [])
      .filter(e => e && typeof e.event === 'string' && typeof e.from === 'string' && typeof e.until === 'string' && cleanText(e.event));
    const validMods = (Array.isArray(data.mods) ? data.mods : [])
      .map(m => String(m ?? '').trim())
      .filter(m => /^[1-9][0-9]*$/.test(m));
    const liveChange = nextLiveChange(data);
    const eventLines = validEvents.map(e => cleanText(e.event) + ' · ' + cleanText(e.from) + ' until ' + cleanText(e.until) + ' (host dates, applies on launch)');
    for (const line of eventLines) content.append(node('p', line));

    const choices = node('div', undefined, 'ranges');
    const formats = node('div', undefined, 'ranges');
    formats.setAttribute('aria-label', 'Guide format');
    const review = node('label');
    const approved = node('input');
    approved.type = 'checkbox';
    review.append(approved, node('span', ' I reviewed this public guide.'));
    const preview = node('pre');
    const actions = node('div', undefined, 'ranges');
    const notice = node('p');
    notice.setAttribute('role', 'status');
    function field(label, available) {
      const wrapper = node('label');
      const box = node('input');
      box.type = 'checkbox';
      box.disabled = !available;
      box.onchange = () => { approved.checked = false; update(); };
      wrapper.append(box, node('span', ' ' + label + (available ? '' : ' (unavailable)')));
      choices.append(wrapper);
      return box;
    }
    const map = field('Map', Boolean(publicMap));
    const rates = field('Delivered rates', validRates.length);
    const events = field('Yearly events', eventLines.length);
    const mods = field('Public mod links', validMods.length);
    let format = 'markdown';
    const formatButtons = {};
    for (const [key, label] of [['markdown', 'Markdown'], ['discord', 'Discord'], ['html', 'Standalone HTML']]) {
      const b = button(label, () => {
        if (format === key) return;
        format = key;
        approved.checked = false;
        update();
      });
      formatButtons[key] = b;
      formats.append(b);
    }

    function update() {
      for (const [key, b] of Object.entries(formatButtons)) b.setAttribute('aria-pressed', String(format === key));
      const items = [{ text: 'Host snapshot ' + hostTime }];
      if (map.checked) items.push({ text: 'Map · ' + publicMap });
      if (rates.checked) {
        items.push({ text: 'Delivered rates (in-game application unverified)' });
        items.push({ text: validRates.map(rate => cleanText(rate.label) + ' ' + rate.value + '×').join(' · ') });
        if (liveChange) items.push({ text: 'Next planned live settings change at ' + liveChange + '. New rates await confirmation.' });
      }
      if (events.checked) for (const line of eventLines) items.push({ text: line });
      if (mods.checked) for (const mod of validMods) items.push({ mod });
      const ready = items.length > 1;
      const mdBlocks = [
        '## ASA community guide',
        ...items.map(item => item.mod
          ? 'Mod ' + item.mod + ' · https://www.curseforge.com/projects/' + item.mod
          : escapeMarkdown(item.text)),
      ];
      const markdownText = mdBlocks.join('\n\n');
      const chunks = discordChunks(mdBlocks);
      const htmlBody = items.map(item => item.mod
        ? '<p><a rel="noreferrer" href="https://www.curseforge.com/projects/' + item.mod + '">Mod ' + item.mod + '</a></p>'
        : '<p>' + escapeHtml(item.text) + '</p>').join('\n');
      const htmlText = '<!doctype html><html lang="en"><meta charset="utf-8">' +
        '<meta http-equiv="Content-Security-Policy" content="default-src \'none\'; base-uri \'none\'; form-action \'none\'">' +
        '<meta name="viewport" content="width=device-width, initial-scale=1">' +
        '<title>ASA community guide</title><body><h1>ASA community guide</h1>' + htmlBody + '</body></html>';
      preview.textContent = !ready
        ? 'Select at least one field.'
        : format === 'discord'
          ? chunks.join('\n\n—— next Discord message ——\n\n')
          : format === 'html'
            ? htmlText
            : markdownText;
      actions.replaceChildren();
      notice.textContent = '';
      approved.disabled = !ready;
      if (!ready) {
        approved.checked = false;
        return;
      }
      // Recheck the exact reviewed fields, including the host date and offset.
      // The snapshot minute stays fixed so long guides can be copied in parts.
      const selected = d => JSON.stringify([
        stampScope(d.hostTime),
        map.checked && (typeof d.map === 'string' ? cleanText(d.map) : null),
        rates.checked && [d.rates, nextLiveChange(d)],
        events.checked && d.events,
        mods.checked && d.mods,
      ]);
      const original = selected(data);
      function exportButton(label, write, success) {
        const current = () => active() && approved.checked && actions.parentNode === content && b.parentNode === actions;
        const b = button(label, async () => {
          if (!current() || b.disabled) return;
          b.disabled = true;
          notice.textContent = 'Checking the guide against the host…';
          let fresh;
          try {
            fresh = await fetchCalendar(request.signal);
          } catch {
            if (current()) {
              approved.checked = false;
              content.replaceChildren();
              status.textContent = 'Unable to verify access. Refresh to review the guide again.';
            }
            return;
          }
          if (!current()) return;
          if (selected(fresh) !== original) {
            approved.checked = false;
            content.replaceChildren();
            status.textContent = 'Guide data changed. Refresh and review the new preview.';
            return;
          }
          try {
            await write();
            if (current()) notice.textContent = success;
          } catch {
            if (current()) notice.textContent = 'Export unavailable. Select and copy the preview manually.';
          } finally {
            b.disabled = !current();
          }
        });
        b.disabled = !approved.checked;
        actions.append(b);
      }
      function download(extension, type, text) {
        const url = URL.createObjectURL(new Blob([text], { type: type + ';charset=utf-8' }));
        try {
          const link = node('a');
          link.href = url;
          link.download = 'asa-community-guide.' + extension;
          link.click();
        } finally {
          setTimeout(() => URL.revokeObjectURL(url), 1000);
        }
      }
      if (format === 'discord') {
        chunks.forEach((chunk, i) => {
          exportButton('Copy Discord ' + (i + 1) + '/' + chunks.length, () => navigator.clipboard.writeText(chunk), 'Copied to clipboard.');
        });
        return;
      }
      if (format === 'html') {
        exportButton('Save HTML', () => download('html', 'text/html', htmlText), 'HTML download requested.');
        return;
      }
      exportButton('Copy Markdown', () => navigator.clipboard.writeText(markdownText), 'Copied to clipboard.');
      exportButton('Save Markdown', () => download('md', 'text/markdown', markdownText), 'Markdown download requested.');
    }
    approved.onchange = update;
    update();
    content.append(node('h3', 'Community guide'), node('p', 'Choose what to include. Nothing is posted. Addresses and private names are omitted.'),
      choices, formats, preview, review, actions, notice);
  }

  async function fetchCalendar(signal) {
    const response = await api('servers/' + encodeURIComponent(id) + '/calendar', signal);
    if (active() && response.status === 401) signOut('Access refused. Connect again.');
    if (!response.ok) throw new Error();
    const data = await response.json();
    if (data.id !== id) throw new Error();
    return data;
  }

  async function load() {
    if (request) request.abort();
    const pending = new AbortController();
    request = pending;
    content.replaceChildren();
    status.textContent = 'Reading the host calendar…';
    try {
      const data = await fetchCalendar(pending.signal);
      if (!active() || request !== pending) return;
      // fetchCalendar verifies the server identity before returning.
      status.textContent = 'Host time ' + cleanText(data.hostTime);
      render(data);
    } catch {
      if (!active() || request !== pending) return;
      content.replaceChildren();
      status.textContent = 'Calendar unavailable. Check your access and refresh.';
    }
  }
  load();
}
