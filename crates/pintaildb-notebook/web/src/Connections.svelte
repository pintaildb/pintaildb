<script lang="ts">
  // The connections the database has (the engine's persistent secrets, for S3, R2, Google Cloud Storage, Azure and
  // web files), which the open notebook uses, and a form to add one. Credentials go to the engine, which keeps them
  // in its secret folder, readable by you alone; the notebook file keeps only the names it uses.
  import { onMount, tick } from 'svelte';
  import {
    addConnection,
    checkConnection,
    connections as listConnections,
    removeConnection,
    type Connection,
    type ConnectionCheck,
    type ConnectionKind,
  } from './api.svelte';

  interface Props {
    /** the names the open notebook uses; whether it is one that can (it has a file) */
    used: string[];
    onused: (names: string[]) => void;
    canUse: boolean;
  }
  let { used, onused, canUse }: Props = $props();

  let list = $state<Connection[]>([]);
  let kinds = $state<ConnectionKind[]>([]);
  let directory = $state<string | null>(null);
  let problem = $state<string | null>(null);
  let removing = $state<string | null>(null);

  export async function load() {
    try {
      const got = await listConnections();
      list = got.connections;
      kinds = got.kinds;
      directory = got.directory;
      problem = null;
    } catch (e) {
      problem = (e as Error).message;
    }
  }
  onMount(load);

  const has = (name: string) => list.some((c) => c.name.toLowerCase() === name.toLowerCase());
  const isUsed = (name: string) => used.some((u) => u.toLowerCase() === name.toLowerCase());
  // what the notebook uses that isn't set up here
  const missing = $derived(used.filter((u) => !has(u)));
  const label = (type: string) => kinds.find((k) => k.type === type)?.label ?? type;

  function toggle(name: string) {
    onused(isUsed(name) ? used.filter((u) => u.toLowerCase() !== name.toLowerCase()) : [...used, name]);
  }

  async function remove(name: string) {
    try {
      await removeConnection(name);
      removing = null;
      if (isUsed(name)) onused(used.filter((u) => u.toLowerCase() !== name.toLowerCase()));
      await load();
    } catch (e) {
      problem = (e as Error).message;
    }
  }

  // the form
  let dialogEl = $state<HTMLDialogElement>();
  let form = $state({ name: '', type: 's3', provider: '', scope: '', options: {} as Record<string, string>, use: true });
  let formError = $state<string | null>(null);
  let saving = $state(false);
  let checkPath = $state('');
  let checked = $state<ConnectionCheck | null>(null);
  let checking = $state(false);
  const kind = $derived(kinds.find((k) => k.type === form.type) ?? kinds[0]);
  const example = $derived(kind ? `${kind.prefixes[0]}${kind.type === 'http' ? 'api.example.com/' : kind.type === 'azure' ? 'container/' : 'bucket/'}` : '');
  const provider = $derived(kind?.providers.find((p) => p.name === form.provider) ?? kind?.providers[0]);

  /** Opens the form; `name` for a connection the notebook names but this machine lacks. */
  export async function add(name = '') {
    if (!kinds.length) await load();
    form = { name, type: 's3', provider: '', scope: '', options: {}, use: canUse };
    formError = null;
    checked = null;
    checkPath = '';
    dialogEl?.showModal();
    await tick();
    document.getElementById('connection-name')?.focus();
  }

  function pickType(type: string) {
    form.type = type;
    form.provider = '';
    form.options = {};
  }

  async function save(e: SubmitEvent) {
    e.preventDefault();
    if (!provider) return;
    saving = true;
    formError = null;
    const options: Record<string, string> = {};
    for (const o of provider.options) {
      const v = form.options[o.key]?.trim();
      if (v) options[o.key] = v;
    }
    try {
      await addConnection({
        name: form.name.trim(),
        type: form.type,
        provider: provider.name,
        scope: form.scope.split(/\s+/).filter(Boolean),
        options,
      });
      const name = form.name.trim();
      if (canUse && form.use && !isUsed(name)) onused([...used, name]);
      // the form's secrets leave the page's memory with it
      form.options = {};
      dialogEl?.close();
      await load();
    } catch (err) {
      formError = (err as Error).message;
    } finally {
      saving = false;
    }
  }

  async function check(e: SubmitEvent) {
    e.preventDefault();
    if (!checkPath.trim()) return;
    checking = true;
    try {
      checked = await checkConnection(checkPath);
    } catch (err) {
      checked = { error: (err as Error).message };
    } finally {
      checking = false;
    }
  }

  function closeForm() {
    form.options = {};
    dialogEl?.close();
  }
</script>

<div id="side-connections">
  {#if problem}<p class="problem" role="alert">{problem}</p>{/if}
  <ul class="list">
    {#each missing as name (name)}
      <li class="missing">
        <span class="row">
          <span class="name">{name}</span>
          <span class="warn">not set up here</span>
        </span>
        <span class="acts">
          <button type="button" class="small" onclick={() => add(name)}>Set up</button>
          <button type="button" class="small" onclick={() => toggle(name)} title="The notebook no longer names it">Forget</button>
        </span>
      </li>
    {/each}
    {#each list as c (c.name)}
      <li>
        <span class="row" title={[label(c.type), c.provider, ...c.scope, ...c.details.map(([k, v]) => `${k}: ${v}`)].join('\n')}>
          {#if canUse}
            <input type="checkbox" checked={isUsed(c.name)} onchange={() => toggle(c.name)} aria-label="This notebook uses {c.name}" />
          {/if}
          <span class="name">{c.name}</span>
          <span class="kind">{label(c.type)}{c.persistent ? '' : ' · this session'}</span>
        </span>
        {#if c.scope.length}<span class="scope">{c.scope.join(', ')}</span>{/if}
        {#if removing === c.name}
          <span class="acts confirm" role="group" aria-label="Remove {c.name}?">
            Remove it everywhere?
            <button type="button" class="small danger" onclick={() => remove(c.name)}>Remove</button>
            <button type="button" class="small" onclick={() => (removing = null)}>Keep</button>
          </span>
        {:else}
          <button type="button" class="x" onclick={() => (removing = c.name)} aria-label="Remove {c.name}" title="Remove the connection (for every notebook on this machine)">×</button>
        {/if}
      </li>
    {:else}
      {#if !missing.length && !problem}<li class="empty">S3, Azure, Google Cloud Storage and web files you read with credentials.</li>{/if}
    {/each}
  </ul>
</div>

<dialog bind:this={dialogEl} aria-labelledby="connection-title" onclose={() => (form.options = {})}>
  <h2 id="connection-title">Add a connection</h2>
  {#if kind && provider}
    <form onsubmit={save} autocomplete="off">
      <label for="connection-name">Name</label>
      <input id="connection-name" bind:value={form.name} placeholder="lake" spellcheck="false" required />
      <div class="two">
        <span>
          <label for="connection-type">Kind</label>
          <select id="connection-type" value={form.type} onchange={(e) => pickType(e.currentTarget.value)}>
            {#each kinds as k (k.type)}<option value={k.type}>{k.label}</option>{/each}
          </select>
        </span>
        {#if kind.providers.length > 1}
          <span>
            <label for="connection-provider">Credentials</label>
            <select id="connection-provider" value={provider.name} onchange={(e) => ((form.provider = e.currentTarget.value), (form.options = {}))}>
              {#each kind.providers as p (p.name)}<option value={p.name}>{p.label}</option>{/each}
            </select>
          </span>
        {/if}
      </div>
      {#each provider.options as o (provider.name + o.key)}
        <label for="connection-{o.key}">{o.label}{o.required ? '' : ' (optional)'}</label>
        {#if o.boolean}
          <select id="connection-{o.key}" bind:value={form.options[o.key]}>
            <option value="">default</option>
            <option value="true">yes</option>
            <option value="false">no</option>
          </select>
        {:else}
          <input
            id="connection-{o.key}"
            type={o.secret ? 'password' : 'text'}
            bind:value={form.options[o.key]}
            required={o.required}
            spellcheck="false"
            autocomplete={o.secret ? 'new-password' : 'off'} />
        {/if}
        {#if o.hint}<p class="hint">{o.hint}</p>{/if}
      {/each}
      <label for="connection-scope">For the URLs starting with (optional)</label>
      <input id="connection-scope" bind:value={form.scope} placeholder={example} spellcheck="false" />
      <p class="hint">One or more, by spaces; every {kind.prefixes[0]} URL when none. The longest that matches a URL wins.</p>
      {#if canUse}
        <label class="choice"><input type="checkbox" bind:checked={form.use} /> This notebook uses it</label>
      {/if}
      <p class="hint kept">
        Kept by the database in {directory ?? 'its secret folder'}, readable only by you, for every notebook, <code>--run</code> and the shell. Never in the notebook file.
      </p>
      {#if formError}<p class="problem" role="alert">{formError}</p>{/if}
      <div class="actions">
        <button class="btn" type="button" onclick={closeForm}>Cancel</button>
        <button class="btn pri" type="submit" disabled={saving}>{saving ? 'Saving…' : 'Save'}</button>
      </div>
    </form>
    <form class="check" onsubmit={check}>
      <label for="connection-check">Check a URL: which connection it uses, and what is there</label>
      <span class="row">
        <input id="connection-check" bind:value={checkPath} placeholder="{example}folder/" spellcheck="false" />
        <button class="btn" type="submit" disabled={checking}>{checking ? 'Checking…' : 'Check'}</button>
      </span>
      {#if checked}
        <div class="checked" role="status">
          {#if checked.error}
            <p class="problem">{checked.error}</p>
          {:else}
            <p>{checked.connection ? `Uses ${checked.connection}.` : 'No connection matches it: read without credentials.'}</p>
            {#if checked.files}
              {#if checked.files.length}
                <ul>{#each checked.files as f (f)}<li>{f}</li>{/each}</ul>
                {#if checked.more}<p class="hint">and more</p>{/if}
              {:else}
                <p class="hint">No files there.</p>
              {/if}
            {/if}
          {/if}
        </div>
      {/if}
    </form>
  {/if}
</dialog>

<style>
  .list { list-style: none; margin: 0 0 4px; padding: 0; }
  .list li { position: relative; padding: 5px 24px 5px 8px; border-radius: 6px; font-size: 13.5px; }
  .list li:hover { background: var(--active); }
  .row { display: flex; align-items: baseline; gap: 6px; min-width: 0; }
  .name { font: 12.5px var(--mono); color: var(--ink); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .kind { color: var(--mute); font-size: 12px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
  .scope { display: block; color: var(--mute); font: 11.5px var(--mono); overflow: hidden; text-overflow: ellipsis; white-space: nowrap; margin-left: 2px; }
  .list input[type='checkbox'] { margin: 0; align-self: center; }
  .missing .warn { color: var(--err); font-size: 12px; }
  .acts { display: flex; flex-wrap: wrap; gap: 4px; align-items: center; margin-top: 4px; font-size: 12.5px; color: var(--mute); }
  .x { position: absolute; right: 4px; top: 4px; border: 0; background: none; color: var(--mute); cursor: pointer; font-size: 15px; line-height: 1; padding: 2px 5px; border-radius: 4px; opacity: 0; }
  li:hover .x, .x:focus-visible { opacity: 1; }
  .x:hover { color: var(--ink); background: var(--line); }
  .empty { color: var(--mute); font-size: 13px; padding: 4px 8px; }
  .problem { color: var(--err); font-size: 13px; margin: 6px 0; overflow-wrap: anywhere; }
  .small { font: 500 12.5px Inter, sans-serif; border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 6px; padding: 2px 8px; cursor: pointer; }
  .small:hover { border-color: var(--ink); }
  .small.danger { background: var(--err); border-color: var(--err); color: #fff; }
  .small:focus-visible, .x:focus-visible { outline: 2px solid var(--acc); }

  dialog { border: 1px solid var(--line); border-radius: 12px; background: var(--bg); color: var(--ink); padding: 20px 22px; width: min(520px, calc(100vw - 32px)); max-height: calc(100vh - 32px); box-shadow: 0 12px 40px rgb(0 0 0 / 0.25); }
  dialog::backdrop { background: rgb(0 0 0 / 0.35); }
  h2 { font: 600 17px Inter, system-ui, sans-serif; margin: 0 0 12px; }
  label { display: block; font-size: 13px; font-weight: 500; margin: 10px 0 4px; }
  input:not([type='checkbox']), select { width: 100%; box-sizing: border-box; font: 13px var(--mono); padding: 6px 8px; border: 1px solid var(--line); border-radius: 6px; background: var(--bg); color: var(--ink); }
  input:focus-visible, select:focus-visible { outline: 2px solid var(--acc); outline-offset: 1px; }
  .two { display: flex; gap: 10px; }
  .two > span { flex: 1; }
  .hint { color: var(--mute); font-size: 12px; margin: 3px 0 0; }
  .kept { margin-top: 12px; }
  .choice { display: flex; gap: 6px; align-items: center; font-weight: 400; }
  .actions { display: flex; justify-content: flex-end; gap: 8px; margin-top: 14px; }
  .btn { font: 500 14px Inter, system-ui, sans-serif; border: 1px solid var(--line); background: var(--bg); color: var(--ink); border-radius: 8px; padding: 0 12px; height: 32px; cursor: pointer; white-space: nowrap; }
  .btn:hover:not(:disabled) { border-color: var(--ink); }
  .btn:disabled { opacity: 0.5; }
  .btn.pri { background: var(--cell-on-bar); color: var(--on-accent); border-color: var(--cell-on-bar); }
  .btn:focus-visible { outline: 2px solid var(--acc); outline-offset: 2px; }
  .check { border-top: 1px solid var(--line); margin-top: 16px; padding-top: 4px; }
  .check .row { gap: 8px; align-items: center; }
  .checked { font-size: 13px; margin-top: 8px; }
  .checked p { margin: 4px 0; }
  .checked ul { margin: 4px 0; padding-left: 18px; font: 12px var(--mono); }
</style>
