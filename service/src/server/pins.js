const $ = selector => document.querySelector(selector);
const dialog = $('dialog');
let data, selection;

// Pin names, including those from arbitrary manifests, are always plain text.
function add(parent, tag, text = '', className = '') {
  const element = document.createElement(tag);
  element.textContent = text;
  element.className = className;
  parent.append(element);
  return element;
}

function size(bytes) {
  if (bytes == null) return 'Unknown';
  for (const unit of ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB']) {
    if (bytes < 1024 || unit === 'PiB') return `${+bytes.toFixed(2)} ${unit}`;
    bytes /= 1024;
  }
}

function compare(pin) {
  if (!data.installed || !pin.package) return 'Unknown';
  const versions = new Set(data.installed.filter(p => p.name === pin.package).map(p => p.version.replace(/^v/, '')));
  if (!versions.size) return 'Not installed';
  if (versions.has(pin.version)) return 'Installed';
  if (versions.size !== 1) return 'Unknown';
  pin.current = [...versions][0];
  // Never infer age from upload order, or guess at custom version formats.
  const numeric = /^\d+\.\d+\.\d+$/;
  if (!numeric.test(pin.version) || !numeric.test(pin.current)) return 'Unknown';
  const current = pin.current.split('.').map(BigInt);
  for (const [i, part] of pin.version.split('.').map(BigInt).entries()) {
    if (part !== current[i]) return part < current[i] ? 'Older' : 'Newer';
  }
  return 'Unknown';
}

function render() {
  const body = $('tbody');
  body.replaceChildren();
  const query = $('#search').value.trim().toLowerCase();
  for (const pin of data.pins) {
    const source = pin.files ? 'Release Pinner' : 'Other Kubo';
    if ($('#source').value && $('#source').value !== source) continue;
    if ($('#status').value && $('#status').value !== pin.status) continue;
    if (![pin.package, pin.version, pin.cid, pin.architecture].join(' ').toLowerCase().includes(query)) continue;
    const row = add(body, 'tr');
    const name = add(row, 'td');
    add(name, 'strong', pin.package || 'Unidentified pin');
    add(name, 'span', `${source} · ${pin.kind || 'Missing from Kubo'}`);
    const version = add(row, 'td', pin.version || 'Unknown');
    add(version, 'span', pin.architecture || '');
    const status = add(row, 'td');
    add(status, 'span', pin.status, `badge ${pin.status.toLowerCase()}`);
    if (pin.current) add(status, 'span', `${pin.current} installed`);
    const date = pin.pinned_at && new Date(pin.pinned_at * 1000);
    add(row, 'td', date ? date.toLocaleDateString(undefined, {dateStyle:'medium'}) : 'Unknown').title = date || '';
    const details = add(add(row, 'td'), 'details');
    add(details, 'summary', `${pin.cid.slice(0, 6)}…${pin.cid.slice(-5)}`);
    add(details, 'code', pin.cid);
    if (pin.files) {
      add(details, 'strong', 'Verified files · SHA-256');
      for (const file of pin.files) {
        add(details, 'span', `${file.name} · ${size(file.size)}`);
        add(details, 'code', file.sha256);
      }
    } else add(details, 'small', 'Unverified. Metadata comes from the local manifest when available.');
    add(row, 'td', size(pin.bytes));
    const actions = add(row, 'td');
    if (!data.readOnly) add(actions, 'button', pin.kind ? 'Unpin' : 'Clear record').onclick = () => ask(pin);
  }
  $('#count').textContent = `Pins (${body.rows.length})`;
  $('#empty').hidden = !!body.rows.length;
  $('#empty').textContent = data.pins.length ? 'No pins match these filters.' : 'No pins on this node.';
}

async function load(message = '') {
  $('#refresh').disabled = true;
  $('#content').hidden = true;
  $('#notice').textContent = 'Reading pins from Kubo…';
  try {
    const response = await fetch('/inventory');
    if (!response.ok) throw new Error(await response.text());
    data = await response.json();
    $('#warning').textContent = data.installed ? '' : 'Dappmanager is unavailable. Check installed versions before unpinning.';
    $('#access').textContent = data.readOnly ? 'Read only. Set service.operator_token_sha256 in config.yaml and restart the package to enable cleanup.' : '';
    $('#gc').hidden = data.readOnly;
    $('#quotas').replaceChildren();
    for (const q of data.quotas) {
      const card = add($('#quotas'), 'article');
      const line = add(card, 'div', '', 'line');
      add(line, 'strong', q.package);
      add(line, 'strong', `${Math.round(100 * q.used / q.limit)}%`);
      const bar = add(card, 'progress', '', q.used >= q.limit ? 'full' : '');
      bar.setAttribute('aria-label', q.package);
      bar.max = q.limit;
      bar.value = q.used;
      add(card, 'small', `${size(q.used)} of ${size(q.limit)} used`);
    }
    for (const pin of data.pins) pin.status = compare(pin);
    render();
    $('#content').hidden = false;
    $('#notice').textContent = message;
  } catch (error) {
    $('#notice').textContent = `${message} Could not load pins. ${error.message} Try Refresh.`;
  } finally {
    $('#refresh').disabled = false;
  }
}

function ask(pin) {
  selection = pin;
  const action = !pin ? 'Run garbage collection' : pin.kind ? 'Unpin' : 'Clear record';
  $('#title').textContent = `${action}?`;
  $('#confirm').textContent = action;
  $('#target').textContent = pin ? [pin.package || 'Unidentified pin', pin.version, pin.architecture, pin.status].filter(Boolean).join(' · ') : 'This affects the entire Kubo repository.';
  $('#cid').textContent = pin?.cid || '';
  $('#explain').textContent = !pin ? 'Kubo will permanently delete all unreachable, unpinned blocks, including data unrelated to these releases. This can take several minutes.'
    : !pin.kind ? 'This CID is missing from Kubo. Release its quota and hide its records. The service keeps the original file digests for future retries.'
    : 'This removes the local pin for this CID and all its release records from active use. Unpinning cannot recall copies other nodes already hold. It does not uninstall an app.';
  $('#error').textContent = '';
  dialog.showModal();
}

$('form').onsubmit = async event => {
  event.preventDefault();
  const pin = selection;
  $('#cancel').disabled = $('#confirm').disabled = true;
  $('#error').textContent = 'Waiting for Kubo…';
  try {
    const response = await fetch(pin ? '/unpin' : '/gc', {
      method:'POST', headers:{Authorization:`Bearer ${$('#token').value.trim()}`, 'Content-Type':'application/json'},
      body:pin ? JSON.stringify({cid:pin.cid, missing:!pin.kind}) : undefined,
    });
    if (!response.ok) throw new Error(await response.text());
    dialog.close();
    await load(!pin ? 'Garbage collection finished.' : pin.kind ? 'Unpinned. Run garbage collection to reclaim unused space.' : 'Cleared the missing record.');
  } catch (error) {
    $('#error').textContent = error.message;
  } finally {
    $('#cancel').disabled = $('#confirm').disabled = false;
  }
};
dialog.oncancel = event => { if ($('#confirm').disabled) event.preventDefault(); };
dialog.onclose = () => { $('#token').value = ''; };
$('#cancel').onclick = () => dialog.close();
$('#gc').onclick = () => ask(null);
$('#refresh').onclick = () => load();
$('#search').oninput = $('#source').onchange = $('#status').onchange = render;
load();
