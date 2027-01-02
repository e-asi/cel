// Build from a Cel checkout. The published site only needs the resulting static asset.
import { execFileSync } from 'node:child_process';
import { mkdir, readFile, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import GithubSlugger from 'github-slugger';
import MarkdownIt from 'markdown-it';

const project = fileURLToPath(new URL('../', import.meta.url));
const root = path.resolve(project, '../..');
const sources = {
  'why-cel': 'docs/architecture/为什么设计Cel语言.md',
  'language-overview': 'docs/architecture/Cel语言全景导览.md',
  'ecosystem-overview': 'docs/architecture/Cel标准库与生态全景.md',
  'project-guide': 'docs/guide/README.md',
  cli: 'docs/guide/cli.md',
  shell: 'docs/guide/Shell.md',
  'actor-guide': 'docs/services/actor.md',
  'selective-receive': 'docs/language/Ref与选择性接收.md',
  'network-guide': 'docs/services/network.md',
  'service-lifecycle': 'examples/service-lifecycle/README.md',
  'supervised-pool': 'examples/supervised-pool/README.md',
  observer: 'docs/guide/模块加载与Observer.md',
  'observer-incident': 'examples/cel-website/docs/zh/observer-incident.md',
  'project-test-drive': 'examples/cel-website/docs/zh/project-test-drive.md',
  'deploy-guide': 'docs/deployment/README.md',
  'toolchain-distribution': 'docs/deployment/发布打包指南.md',
  'hot-update': 'docs/deployment/hot-update.md',
  'stdlib-conventions': 'docs/api/使用约定.md',
  embedding: 'docs/embedding/README.md',
  'language-reference': 'docs/language/语言参考.md',
  semantics: 'docs/language/语义契约.md',
  ownership: 'docs/language/Actor数据所有权与回收.md',
  'term-wire': 'docs/language/Term二进制格式.md',
  compiler: 'docs/architecture/compiler-design.md',
  backends: 'docs/architecture/执行器共同约束与后端契约.md',
  scheduler: 'docs/architecture/runtime-design.md',
  'data-services': 'docs/architecture/data-services.md',
  durability: 'docs/architecture/release-durability.md',
  optimization: 'docs/architecture/性能优化方案与原理.md',
  'io-design': 'docs/architecture/io-distribution.md',
  'sd-values-and-aggregates': 'docs/system-design/values-and-aggregates.md',
  'sd-ordered-map': 'docs/system-design/ordered-map.md',
  'sd-sequences-and-bytes': 'docs/system-design/sequences-and-bytes.md',
  'sd-pattern-matching': 'docs/system-design/pattern-matching.md',
  'sd-ownership-and-borrowing': 'docs/system-design/ownership-and-borrowing.md',
  'sd-generics-traits-and-tail-calls': 'docs/system-design/generics-traits-and-tail-calls.md',
  'sd-actor-messaging': 'docs/system-design/actor-messaging.md',
  'sd-scheduler-and-resumable-jit': 'docs/system-design/scheduler-and-resumable-jit.md',
  'sd-wait-registry-and-timers': 'docs/system-design/wait-registry-and-timers.md',
  'sd-shared-tables-and-slot-dir': 'docs/system-design/shared-tables-and-slot-dir.md',
  'sd-memory-and-code-lifetime': 'docs/system-design/memory-and-code-lifetime.md',
  'sd-distributed-wire-and-flow-control': 'docs/system-design/distributed-wire-and-flow-control.md',
  'jit-report': 'tests/performance/handler-jit/history/2026-11-26/report.md',
  'table-report': 'tests/performance/tables/history/2026-12-02/optimization.md',
  validation: 'docs/validation/README.md',
  benchmarks: 'tests/performance/README.md'
};
const keys = new Map(Object.entries(sources).map(([key, filename]) => [filename, key]));
const sectionLinks = [];
const revision = execFileSync('git', ['rev-parse', 'HEAD'], { cwd: root, encoding: 'utf8' }).trim();
const repository = 'https://github.com/e-asi/cel';
const repoLink = (filename, kind = 'blob') => repository + '/' + kind + '/' + revision + '/' +
  filename.split('/').map(encodeURIComponent).join('/');

const markdown = new MarkdownIt({ html: false });
const defaultLink = markdown.renderer.rules.link_open;
markdown.renderer.rules.link_open = (tokens, index, options, env, self) => {
  const token = tokens[index];
  const href = token.attrGet('href');
  if (href && !/^(?:[a-z][a-z\d+.-]*:|\/\/)/i.test(href)) {
    const dest = new URL(href, 'https://repo.invalid/' + env.filename);
    const filename = decodeURIComponent(dest.pathname.slice(1));
    const key = keys.get(filename);
    if (key) {
      const fragment = decodeURIComponent(dest.hash.slice(1));
      if (fragment) sectionLinks.push({ from: env.filename, filename, fragment, language: env.language });
      const query = fragment ? '?section=' + encodeURIComponent(fragment) : '';
      token.attrSet('href', '#/__LANG__/docs/read/' + key + query);
    } else {
      const kind = filename.endsWith('/') ? 'tree' : 'blob';
      token.attrSet('href', repoLink(filename, kind) + dest.search + dest.hash);
    }
  }
  return defaultLink ? defaultLink(tokens, index, options, env, self) : self.renderToken(tokens, index, options);
};

function render(source, filename, language) {
  const env = { filename, language };
  const tokens = markdown.parse(source, env);
  const slugger = new GithubSlugger();
  const sections = [];
  let title = '';
  for (let index = 0; index < tokens.length; index++) {
    const token = tokens[index];
    if (token.type !== 'heading_open') continue;
    const heading = tokens[index + 1].children.map(child => child.content).join('');
    const id = slugger.slug(heading);
    sections.push({ id, level: token.tag, heading });
    token.attrSet('id', id);
    if (token.tag === 'h1' && !title) {
      title = heading;
      // The reader uses this title as its H1. Keep the original heading target for links.
      token.tag = 'span';
      tokens[index + 1].children = [];
      tokens[index + 2].tag = 'span';
    }
  }
  if (!title) throw new Error('Missing document title in ' + filename);
  return { title, sections, html: markdown.renderer.render(tokens, markdown.options, env) };
}

const articles = {};
for (const [key, filename] of Object.entries(sources)) {
  const [original, english] = await Promise.all([
    readFile(path.join(root, filename), 'utf8'),
    readFile(path.join(project, 'docs/en', key + '.md'), 'utf8')
  ]);
  const { sections: zhSections, ...zh } = render(original, filename, 'zh');
  const { sections: enSections, ...en } = render(english, filename, 'en');
  if (zhSections.length !== enSections.length || zhSections.some(({ level }, i) => level !== enSections[i].level)) {
    throw new Error('English headings must match the source document order and levels: ' + key);
  }
  const sections = zhSections.map(({ id }, i) => ({ zh: id, en: enSections[i].id }));
  const siteOriginal = filename.startsWith('examples/cel-website/docs/zh/');
  articles[key] = { zh, en, url: siteOriginal ? '/articles/zh/' + key + '.md' : repoLink(filename), sections,
    headings: { zh: zhSections, en: enSections },
    markdown: siteOriginal ? original : undefined };
}
for (const { from, filename, fragment, language } of sectionLinks) {
  if (!articles[keys.get(filename)]?.sections.some(section => section[language] === fragment)) {
    throw new Error('Broken section link in ' + from + ' to ' + filename + '#' + fragment);
  }
}
for (const language of ['zh', 'en']) {
  const directory = path.join(project, 'public/articles', language);
  await mkdir(directory, { recursive: true });
  const index = {};
  for (const [key, record] of Object.entries(articles)) {
    if (key === 'index') throw new Error('The article key "index" is reserved for document search.');
    index[key] = {
      title: record[language].title,
      headings: record.headings[language].filter(({ level }) => level === 'h2' || level === 'h3')
        .map(({ id, heading }) => ({ id, heading }))
    };
    const json = JSON.stringify({ ...record[language], url: record.url, sections: record.sections }) + '\n';
    if (Buffer.byteLength(json) > 524288) throw new Error(key + ' exceeds the Cel static asset read limit.');
    await writeFile(path.join(directory, key + '.json'), json);
    if (language === 'zh' && record.markdown !== undefined) {
      await writeFile(path.join(directory, key + '.md'), record.markdown);
    }
  }
  await writeFile(path.join(directory, 'index.json'), JSON.stringify(index) + '\n');
}
console.log('Prepared ' + Object.keys(articles).length + ' bilingual documents from ' + revision.slice(0, 12));
