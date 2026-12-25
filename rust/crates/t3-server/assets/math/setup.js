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
