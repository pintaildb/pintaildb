<script lang="ts">
  // The round button at the left of a cell that runs, an SQL cell or a run cell: it runs the cell, and stops it while
  // it runs.
  interface Props {
    /** the cell runs or waits to: the button stops it */
    busy: boolean;
    label: string;
    title: string;
    disabled?: boolean;
    onclick: () => void;
  }
  let { busy, label, title, disabled = false, onclick }: Props = $props();
</script>

<button type="button" class="run" class:stop={busy} {disabled} {title} aria-label={label} onclick={() => onclick()}>{busy ? '■' : '▶'}</button>

<style>
  /* the blue of the selected cell: one accent in the cell */
  .run { width: 32px; height: 32px; border-radius: 50%; border: 0; background: var(--cell-on-bar); color: var(--on-accent); cursor: pointer; font-size: 12px; display: grid; place-items: center; flex: none; }
  .run.stop { background: var(--ink); color: var(--bg); }
  .run:disabled { opacity: 0.45; cursor: default; }
  .run:focus-visible { outline: 2px solid var(--acc); outline-offset: 2px; }
</style>
