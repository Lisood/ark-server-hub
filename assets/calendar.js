// Never reinterpret a wall-clock timestamp in the browser's time zone.
function showCalendar(id, root) {
  const connection = epoch;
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
  const active = () => epoch === connection && panel.parentNode === root && root.isConnected !== false;
  const status = node('p');
  status.setAttribute('role', 'status');
  const content = node('div');
  const refresh = button('Refresh calendar', load);
  panel.append(refresh, status, content);
  root.replaceChildren(panel);
  let request;

  function render(data) {
    const dates = node('div', undefined, 'ranges');
    const schedule = node('div');
    const days = [...new Set(data.calendar.map(r => r.at.slice(0, 10)))];
    function select(day) {
      schedule.replaceChildren();
      for (const row of data.calendar) {
        if (!day || row.at.slice(0, 10) === day) schedule.append(node('p', row.at + ' · ' + row.action));
      }
      if (!schedule.childNodes.length) schedule.append(node('p', 'No timed entries for this view.'));
    }
    dates.append(button('All days', () => select()));
    for (const day of days) dates.append(button(day, () => select(day)));
    select();
    content.append(node('h3', 'Seven-day calendar'), node('p', 'Saved host schedules and next known timers. Actual times depend on uptime and pending work.'));
    if (data.partial) content.append(node('p', 'Too many daily restarts to project. Review the schedule on the host.'));
    content.append(dates, schedule);
    const eventLines = data.events.map(e => e.event + ' · ' + e.from + ' until ' + e.until + ' (host dates, applies on launch)');
    for (const line of eventLines) content.append(node('p', line));

    const choices = node('div', undefined, 'ranges');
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
    const map = field('Map', data.map);
    const rates = field('Delivered rates', data.rates.length);
    const events = field('Yearly events', eventLines.length);
    const mods = field('Public mod links', data.mods.length);
    const discord = field('Split for Discord', true);
    function update() {
      const lines = ['## ASA community guide', 'Host snapshot ' + data.hostTime];
      if (map.checked) lines.push('Map · ' + data.map.replace(/_/g, '\\_'));
      if (rates.checked) {
        lines.push('Delivered rates (in-game application unverified)');
        lines.push(data.rates.map(rate => rate.label + ' ' + rate.value + '×').join(' · '));
      }
      if (events.checked) lines.push(...eventLines);
      if (mods.checked) for (const mod of data.mods) lines.push('Mod ' + mod + ' · https://www.curseforge.com/projects/' + mod);
      const ready = lines.length > 2;
      const chunks = [''];
      for (const line of lines) {
        const n = chunks.length - 1;
        if (discord.checked && chunks[n].length + line.length + 2 > 2000) chunks.push(line);
        else chunks[n] += (chunks[n] ? '\n\n' : '') + line;
      }
      preview.textContent = ready ? chunks.join('\n\n—— next Discord message ——\n\n') : 'Select at least one field.';
      actions.replaceChildren();
      notice.textContent = '';
      approved.disabled = !ready;
      if (!ready) return;
      // Recheck the exact reviewed fields, including the host date and offset.
      // The snapshot minute stays fixed so long guides can be copied in parts.
      const selected = d => JSON.stringify([
        d.hostTime.slice(0, 10), d.hostTime.slice(-6), map.checked && d.map,
        rates.checked && d.rates, events.checked && d.events, mods.checked && d.mods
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
              content.replaceChildren();
              status.textContent = 'Unable to verify access. Refresh to review the guide again.';
            }
            return;
          }
          if (!current()) return;
          if (selected(fresh) !== original) {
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
            b.disabled = false;
          }
        });
        b.disabled = !approved.checked;
        actions.append(b);
      }
      chunks.forEach((chunk, i) => {
        const label = discord.checked ? 'Copy Discord ' + (i + 1) + '/' + chunks.length : 'Copy Markdown';
        exportButton(label, () => navigator.clipboard.writeText(chunk), 'Copied to clipboard.');
      });
      if (discord.checked) return;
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
      exportButton('Save Markdown', () => download('md', 'text/markdown', chunks[0]), 'Markdown download requested.');
      exportButton('Save HTML', () => {
        const escape = text => text.replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;');
        const body = lines.slice(1).map(line => {
          const mod = /^Mod ([0-9]+) · https:\/\/www\.curseforge\.com\/projects\/\1$/.exec(line);
          if (mod) return '<p><a rel="noreferrer" href="https://www.curseforge.com/projects/' + mod[1] + '">Mod ' + mod[1] + '</a></p>';
          return '<p>' + escape(line.replaceAll('\\_', '_')) + '</p>';
        }).join('\n');
        download('html', 'text/html', '<!doctype html><html lang="en"><meta charset="utf-8">' +
          '<meta http-equiv="Content-Security-Policy" content="default-src \'none\'; base-uri \'none\'">' +
          '<meta name="viewport" content="width=device-width, initial-scale=1">' +
          '<title>ASA community guide</title><body><h1>ASA community guide</h1>' + body + '</body></html>');
      }, 'HTML download requested.');
    }
    approved.onchange = update;
    update();
    content.append(node('h3', 'Community guide'), node('p', 'Choose what to include. Nothing is posted. Addresses and private names are omitted.'),
      choices, preview, review, actions, notice);
  }

  async function fetchCalendar(signal) {
    const response = await api('servers/' + encodeURIComponent(id) + '/calendar', signal);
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
      status.textContent = 'Host time ' + data.hostTime;
      render(data);
    } catch {
      if (!active() || request !== pending) return;
      content.replaceChildren();
      status.textContent = 'Calendar unavailable. Check your access and refresh.';
    }
  }
  load();
}
