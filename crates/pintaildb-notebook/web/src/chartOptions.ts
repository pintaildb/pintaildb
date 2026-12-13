// The FacetViz options of a result's chart: the Chart tab draws them, and a report draws them again off the page, as
// an SVG of its own.

import type { Table } from 'apache-arrow';
import { FacetViz, type ChartOptions, type ThemeInput } from 'facetviz/core';
import 'facetviz/series/line';
import 'facetviz/series/column';
import 'facetviz/series/area';
import 'facetviz/series/scatter';
import 'facetviz/series/pie';
import { PALETTE, columnsOf, plot, stackable, suggest, type ChartSpec, type Plotted, type Stack } from './chart';

const compact = new Intl.NumberFormat(undefined, { notation: 'compact', maximumFractionDigits: 2 });

/** Why the plotted series can't stack ('' when they can). */
export function stackWhy(plotted: Plotted | { error: string }): string {
  if ('error' in plotted) return 'Nothing to stack';
  if (!stackable(plotted.type)) return 'Only column, bar and area charts stack';
  if (plotted.series.length < 2) return 'Pick more Y columns, or split by a column, to stack';
  return '';
}

// The chart's own colours, the page's (app.css) in hex: the chart sits on the result like the rest of it.
const INK = {
  light: { bg: '#ffffff', ink: '#1c2024', mute: '#5f6670', axis: '#cdd2d9', grid: '#eceef1', hidden: '#b3b9c1', tip: '#ffffff', tipLine: '#e3e6ea' },
  dark: { bg: '#0d0d0d', ink: '#e6e8eb', mute: '#9aa1ab', axis: '#3a3f48', grid: '#262a31', hidden: '#5c636d', tip: '#1e2128', tipLine: '#2a2e36' },
};
function chartTheme(dark: boolean): ThemeInput {
  const c = dark ? INK.dark : INK.light;
  return {
    base: dark ? 'dark' : 'light',
    backgroundColor: c.bg,
    axis: { labelColor: c.mute, titleColor: c.mute, lineColor: c.axis, gridLineColor: c.grid },
    legend: { color: c.ink, hiddenColor: c.hidden },
    dataLabel: { color: c.ink },
    tooltip: { backgroundColor: c.tip, borderColor: c.tipLine, color: c.ink },
  };
}

/** The options to draw `spec` (or the chart suggested) of `table` with; null when there is nothing to draw. */
export function chartOptions(table: Table, spec: ChartSpec | null, dark: boolean, height = 360, plotted?: Plotted | { error: string }): ChartOptions | null {
  const columns = columnsOf(table);
  const current = suggest(table, columns, spec);
  if (!current) return null;
  // what the server worked out of every row, or the page's rows
  const p = plotted ?? plot(table, current);
  if ('error' in p) return null;
  const stack: Stack = stackWhy(p) ? 'none' : (current.stack ?? 'none');
  const x = columns[current.x].name;
  const y0 = current.y.length ? columns[current.y[0]].name : '';
  const percent = stack === 'percent';
  const yTitle = p.series.length === 1 || current.by ? (current.aggregate === 'count' ? 'count' : current.aggregate === 'none' ? y0 : `${current.aggregate}(${y0})`) : '';
  return {
    chart: { type: p.type, height, animation: false },
    theme: chartTheme(dark),
    // one set of series colours for both sides, so a series keeps its colour between light and dark
    colors: PALETTE,
    xAxis:
      p.axis === 'text'
        ? { type: 'category', categories: p.categories, title: { text: x } }
        : { type: p.axis === 'time' ? 'datetime' : 'linear', title: { text: x } },
    yAxis: {
      title: { text: percent ? `% of ${yTitle || 'the total'}` : yTitle },
      ...(percent ? { max: 100 } : {}),
      labels: { formatter: (v) => (typeof v !== 'number' ? String(v) : percent ? `${compact.format(v)}%` : compact.format(v)) },
    },
    ...(stack !== 'none' ? { plotOptions: { series: { stacking: stack } } } : {}),
    legend: { enabled: p.series.length > 1 || p.type === 'pie' },
    series: p.type === 'pie' ? [{ name: p.series[0].name, data: p.categories!.map((c, i) => ({ name: c, y: (p.series[0].data[i] as number | null) ?? 0 })) }] : p.series,
  };
}

/** The chart of `spec` over `table` as a standalone SVG, `width` wide, in the light theme; null when there is none. */
export function chartSvg(table: Table, spec: ChartSpec | null, width = 760): string | null {
  const options = chartOptions(table, spec, false, 340);
  if (!options) return null;
  const host = document.createElement('div');
  host.style.cssText = `position: fixed; left: -10000px; top: 0; width: ${width}px; height: 340px;`;
  document.body.appendChild(host);
  try {
    const chart = new FacetViz(host, options);
    const svg = chart.getSVG();
    chart.destroy();
    return svg;
  } catch {
    return null;
  } finally {
    host.remove();
  }
}
