// What Speech Rule Engine and KaTeX need of Node, around `load(name)` (a bundled file's text).
(() => {
  const modules = new Map();
  const files = {
    '@xmldom/xmldom': 'xmldom/index.js',
    'wicked-good-xpath': 'wgxpath.js',
    'speech-rule-engine': 'sre.js',
    katex: 'katex.js',
  };
  const read = (path) => load(`mathmaps/${path.slice(path.lastIndexOf('/') + 1)}`);
  const native = {
    fs: {
      readFileSync: read,
      readFile: (path, _, done) => {
        let text;
        try {
          text = read(path);
        } catch (error) {
          return done(error);
        }
        done(null, text);
      },
    },
    commander: { program: null },
  };
  globalThis.process = { env: {}, argv: [], cwd: () => '/' };
  native.process = globalThis.process;
  globalThis.console = { log() {}, info() {}, warn() {}, error() {} };
  globalThis.global = globalThis;
  globalThis.setTimeout = (run) => void Promise.resolve().then(run);
  globalThis.__dirname = '';
  const resolve = (name, folder) =>
    files[name] ?? `${folder}${name.replace('./', '')}${name.endsWith('.js') ? '' : '.js'}`;
  const requireFrom = (folder) => (name) => {
    if (native[name]) return native[name];
    const path = resolve(name, folder);
    let module = modules.get(path);
    if (!module) {
      module = { exports: {} };
      modules.set(path, module);
      const run = new Function('module', 'exports', 'require', load(path));
      run.call(module.exports, module, module.exports, requireFrom(path.slice(0, path.lastIndexOf('/') + 1)));
    }
    return module.exports;
  };
  globalThis.require = requireFrom('');
  // The rules ask some 350 XPath questions per node of a formula. The library reads each of them
  // anew; here each is read once, and the usual shape, tests of the node's own name and
  // attributes, is answered without the library.
  const xpath = require('wicked-good-xpath');
  const ITERATOR = 5;
  const XHTML = 'http://www.w3.org/1999/xhtml';
  const NAMED = /^self::(\*|[\w-]+)((?:\[[^\][]*\])*)$/;
  const TEST = /^(?:@([\w-]+)(?:="([^"]*)")?|contains\(@([\w-]+), "([^"]*)"\))$/;
  const attribute = (node, name) => node.attributes?.getNamedItem(name)?.value;
  const compileTest = (text) => {
    const [, own, value, within, part] = TEST.exec(text) ?? [];
    if (within) return (node) => (attribute(node, within) ?? '').includes(part);
    if (!own) return null;
    if (value === undefined) return (node) => attribute(node, own) !== undefined;
    return (node) => attribute(node, own) === value;
  };
  const compile = (text) => {
    const [, name, predicates] = NAMED.exec(text) ?? [];
    if (!name) return null;
    const tests = [...predicates.matchAll(/\[([^\]]*)\]/g)].map(([, any]) => any.split(' or ').map(compileTest));
    if (tests.flat().includes(null) || /[A-Z]/.test(name + predicates.replace(/"[^"]*"/g, ''))) return null;
    return (node) =>
      node.nodeType === 1 &&
      (name === '*' ||
        (node.localName.toLowerCase() === name && (node.namespaceURI || XHTML).toLowerCase() === XHTML)) &&
      tests.every((any) => any.some((test) => test(node)));
  };
  const once = (node) => ({ iterateNext: () => { const next = node; node = null; return next; } });
  native['wicked-good-xpath'] = {
    install(window) {
      xpath.install(window);
      const { document } = window;
      const read = new Map();
      document.evaluate = (text, node, resolver, type) => {
        let known = read.get(text);
        if (!known) {
          known = { matches: compile(text) };
          read.set(text, known);
          try {
            known.expression = document.createExpression(text, resolver);
          } catch (error) {
            known.failure = error;
          }
        }
        if (known.failure) throw known.failure;
        if (type !== ITERATOR) return known.expression.evaluate(node, type);
        if (known.matches) return once(known.matches(node) ? node : null);
        // An expression that gives no nodes never does.
        if (known.refusal) throw known.refusal;
        try {
          return known.expression.evaluate(node, type);
        } catch (error) {
          known.refusal = error;
          throw error;
        }
      };
    },
  };
  const sre = require('speech-rule-engine');
  const katex = require('katex');
  let locale = '';
  // `speakTex` of T3, for each formula.
  const speak = (tex, display) => {
    try {
      const markup = katex.renderToString(tex, { output: 'mathml', displayMode: display, throwOnError: true });
      const math = /<math[\s\S]*<\/math>/.exec(markup)?.[0];
      // The annotation repeats the TeX source, which would be read too.
      return math ? sre.toSpeech(math.replace(/<annotation[\s\S]*?<\/annotation>/, '')) : null;
    } catch {
      return null;
    }
  };
  globalThis.speakAll = async (request) => {
    const { language, formulas } = JSON.parse(request);
    if (language !== locale) {
      await sre.setupEngine({ locale: language, domain: 'clearspeak', modality: 'speech' });
      await sre.engineReady();
      locale = language;
    }
    return JSON.stringify(formulas.map(({ tex, display }) => speak(tex, display) ?? null));
  };
})();
