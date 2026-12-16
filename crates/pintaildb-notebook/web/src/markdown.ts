// Markdown cells to HTML. Raw HTML in the source is shown as text, not run (html: false), and markdown-it refuses
// javascript:, vbscript: and data: links other than images, so a notebook from someone else can't run script here.

import MarkdownIt from 'markdown-it';

const md = new MarkdownIt({ html: false, linkify: true, typographer: true });

// links open outside the notebook
const defaultLink = md.renderer.rules.link_open ?? ((tokens, idx, options, _env, self) => self.renderToken(tokens, idx, options));
md.renderer.rules.link_open = (tokens, idx, options, env, self) => {
  tokens[idx].attrSet('target', '_blank');
  tokens[idx].attrSet('rel', 'noopener noreferrer');
  return defaultLink(tokens, idx, options, env, self);
};

export const renderMarkdown = (source: string): string => md.render(source);
