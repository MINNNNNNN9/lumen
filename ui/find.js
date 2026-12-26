// 頁內尋找的「第幾個／共幾個」。WebKit 公開的 API 只說有沒有找到，所以自己數。
// 跑在獨立的 WKContentWorld（見 src/find.rs），網頁看不到、也改不了這裡的函式。
//
// 尋找本身還是 WebKit 做的：它找到後會選取那段文字。這裡把整頁攤平成一個字串，數有幾個符合，
// 再看目前選取的是其中哪一個。攤平的規則照 WebKit 的 TextIterator 與 ICUSearcher，
// 選取的地方對不上任何一個時就不給數字（例如在別的網站的 iframe、封閉的 shadow DOM、PDF 裡）。
(() => {
  const KEY = Symbol.for('lumen.find'); // 用 Symbol，元素的 id 或 name 蓋不掉它
  if (globalThis[KEY]) return;

  const SLICE = 8; // 每做這麼多毫秒就讓出主執行緒，頁面才不會卡住
  const MAX_BUSY = 2000; // 合計最多花這麼多毫秒
  const MAX_CHARS = 5_000_000;
  const MAX_HITS = 9999;
  const FRESH = 5000; // 只改樣式（例如收合選單）時 MutationObserver 不一定知道，所以不重用太久
  const IDLE = 30_000; // 這麼久沒再找，就放掉攤平的文字
  const CHUNK = 32_768;

  // <form> 裡名叫 firstChild 的欄位會蓋掉 form.firstChild，所以一律呼叫原型上的 getter
  const getter = (proto, name) => Function.prototype.call.bind(Object.getOwnPropertyDescriptor(proto, name).get);
  const method = (proto, name) => Function.prototype.call.bind(proto[name]);
  const nodeType = getter(Node.prototype, 'nodeType');
  const firstChild = getter(Node.prototype, 'firstChild');
  const nextSibling = getter(Node.prototype, 'nextSibling');
  const childNodes = getter(Node.prototype, 'childNodes');
  const localName = getter(Element.prototype, 'localName');
  const namespaceURI = getter(Element.prototype, 'namespaceURI');
  const shadowRoot = getter(Element.prototype, 'shadowRoot');
  const clientWidth = getter(Element.prototype, 'clientWidth');
  const clientHeight = getter(Element.prototype, 'clientHeight');
  const attribute = method(Element.prototype, 'getAttribute');
  const documentElement = getter(Document.prototype, 'documentElement');
  const bodyOf = getter(Document.prototype, 'body');
  const selectionOf = method(Document.prototype, 'getSelection');

  // ---------- 摺疊：看起來一樣的字變成同一個 ----------
  // 不分大小寫、全形半形、平假名片假名；找 e 也會找到 é，但找 é 不會找到 e。

  const QUOTES = {
    '"': '\u05f4\u201c\u201d\u201e\u201f\u00ab\u00bb\u2e42\u301d\u301e\u301f\uff02',
    "'": '\u05f3\u2018\u2019\u201a\u201b\u2039\u203a\u300c\u300d\u300e\u300f\ufe41\ufe42\ufe43\ufe44\uff07\uff62\uff63',
  };
  // 只要轉小寫就好的字以外的，要一個一個查。か 加上濁點是另一個字，要一起看
  const ODD = /[\u3041-\u30ff][\u3099\u309a]|[\uff66-\uff9f][\uff9e\uff9f]|[^\x00-\x7f\u0410-\u044f\u3001-\u300b\u3010-\u3011\u3041-\u3096\u3105-\u312f\u3400-\u4dbf\u4e00-\u9fff\uac00-\ud7a3]/gu;
  const IGNORED = /^[\u00ad\u0300-\u036f\u200b\u200c\u200e\u200f\u2060-\u2064\ufe00-\ufe0f\ufeff]$/;
  const collator = new Intl.Collator('en', { sensitivity: 'base' });
  const same = (a, b) => collator.compare(a, b) === 0;
  const folded = new Map();
  for (const [to, all] of Object.entries(QUOTES)) for (const c of all) folded.set(c, to);

  function foldChar(c) {
    let to = folded.get(c);
    if (to !== undefined) return to;
    if (IGNORED.test(c)) {
      to = '';
    } else {
      to = c.normalize('NFKC').toLowerCase();
      // 去掉附加符號後只差在符號的才算同一個字（й 和 и 是不同的字母）
      const bare = c.normalize('NFKD').replace(/[\u0300-\u036f]/g, '').normalize('NFC').toLowerCase();
      if (bare !== to && bare && same(bare, to)) to = bare;
      if (/^[\u00c0-\u024f\u1e00-\u1eff]$/.test(to)) {
        // ø、ł、ß、æ 沒有可以拆開的附加符號
        to = [...'abcdefghijklmnopqrstuvwxyz', 'ss', 'ae', 'oe'].find((x) => same(x, to)) ?? to;
      }
      to = to.replace(/[\u30a1-\u30f6]/g, (k) => String.fromCharCode(k.charCodeAt(0) - 0x60)).replace(/ς/g, 'σ');
    }
    folded.set(c, to);
    return to;
  }

  /** 要找的字。`need` 是有附加符號的字：第幾個 → 原本的寫法。 */
  function foldQuery(query) {
    const need = new Map();
    let text = '';
    for (const [c] of query.normalize('NFC').matchAll(new RegExp(`${ODD.source}|[^]`, 'gu'))) {
      const to = c.match(ODD) ? foldChar(c) : c.toLowerCase();
      if (to.length === 1 && /^[\p{Script=Latin}\p{Script=Greek}\p{Script=Cyrillic}]$/u.test(c)) {
        const exact = c.toLowerCase();
        if (exact !== to && exact !== 'ς' && exact.normalize('NFKC') === exact) need.set(text.length, exact);
      }
      text += to;
    }
    return { text, need };
  }

  // ---------- 攤平 ----------

  const HIDDEN = new Set(['script', 'style', 'noscript', 'template', 'head', 'datalist', 'option', 'optgroup']);
  const SVG_HIDDEN = new Set(['title', 'desc', 'metadata', 'defs', 'symbol', 'clipPath', 'mask', 'pattern', 'marker']);
  // 不是文字、但會把前後的文字隔開
  const REPLACED = new Set(['img', 'video', 'audio', 'canvas', 'object', 'embed', 'iframe', 'frame', 'select', 'progress', 'meter']);
  const SEPARATED = new Set(['button', 'legend', 'output']);
  const TEXT_INPUT = /^(text|search|email|url|tel|number)$/;
  const BLOCK = /^(block|flow-root|list-item|flex|grid|table|table-row|table-caption|table-cell|ruby-text|-webkit-box)$/;
  const BOX = /^(block|flow-root|list-item|flex|grid|table-cell|-webkit-box|inline-(block|flex|grid))$/;
  // 支援的話，WebKit 會找收合的 <details> 與 hidden=until-found，找到再打開
  const REVEALS = 'onbeforematch' in HTMLElement.prototype;

  /** 溢出隱藏而且沒有內容空間（例如收合到高度 0 的選單），裡面的字看不到。 */
  function clips(el, cs, display) {
    if ((cs.overflowX === 'visible' && cs.overflowY === 'visible') || !BOX.test(display)) return false;
    const px = (v) => parseFloat(v) || 0;
    return clientWidth(el) - px(cs.paddingLeft) - px(cs.paddingRight) <= 0
      || clientHeight(el) - px(cs.paddingTop) - px(cs.paddingBottom) <= 0;
  }

  class Text {
    constructor() {
      this.at = performance.now();
      this.dirty = false;
      this.more = false; // 頁面太大，後面的沒有數
      this.parts = [];
      this.length = 0;
      this.last = '';
      // 攤平的字串分成一段一段，每段對應到某個節點裡連續的文字
      this.flat = []; // 在字串裡的位置
      this.node = [];
      this.offset = []; // 在節點裡的位置
      this.size = []; // 在字串裡的長度
      this.source = []; // 在節點裡的長度；和 size 不同時整段算同一個位置
      this.first = new Map(); // 節點 → 第一段
      this.docs = [];
      this.frames = [];
      this.roots = [];
      this.values = new Map(); // 輸入欄位 → 內容
      // 空白的狀態：等著看後面有沒有字的空白、是不是在一行的開頭
      this.space = null;
      this.start = true;
      this.observer = new MutationObserver(() => {
        this.dirty = true;
        this.observer.disconnect();
      });
    }

    usable() {
      return !this.dirty && performance.now() - this.at < FRESH
        && [...this.values].every(([el, value]) => el.value === value)
        && this.frames.every(([el, doc]) => frameDocument(el) === doc);
    }

    watch(root) {
      if (!this.dirty) this.observer.observe(root, { subtree: true, childList: true, characterData: true, attributes: true });
    }

    emit(text, node, offset, source) {
      if (!text) return;
      const i = this.flat.length - 1;
      if (i >= 0 && this.node[i] === node && source === text.length && this.source[i] === this.size[i]
        && this.offset[i] + this.size[i] === offset && this.flat[i] + this.size[i] === this.length) {
        this.size[i] += source;
        this.source[i] += source;
      } else {
        if (!this.first.has(node)) this.first.set(node, i + 1);
        this.flat.push(this.length);
        this.node.push(node);
        this.offset.push(offset);
        this.size.push(text.length);
        this.source.push(source);
      }
      this.parts.push(text);
      this.length += text.length;
      this.last = text[text.length - 1];
    }

    /** 沒有空白問題的一段文字 */
    run(text, node, offset) {
      let from = 0;
      let buffer = '';
      const flush = (to) => {
        this.emit(buffer, node, offset + from, buffer.length);
        buffer = '';
        from = to;
      };
      let done = 0;
      for (const m of text.matchAll(ODD)) {
        buffer += text.slice(done, m.index).toLowerCase();
        const c = m[0];
        const to = foldChar(c);
        done = m.index + c.length;
        if (to.length === c.length) {
          buffer += to;
        } else {
          flush(m.index);
          this.emit(to, node, offset + m.index, c.length);
          from = done;
        }
      }
      buffer += text.slice(done).toLowerCase();
      flush(0);
    }

    flush() {
      if (this.space) this.emit(' ', this.space.node, this.space.offset, 1);
      this.space = null;
    }

    mark() {
      if (this.length && this.last !== '\n') {
        this.parts.push('\n');
        this.length++;
        this.last = '\n';
      }
    }

    /** 換行：前後的空白都不顯示 */
    line() {
      this.space = null;
      this.start = true;
      this.mark();
    }

    /** 隔開但不換行（圖片、輸入欄位），前後的空白照樣顯示 */
    cut() {
      this.flush();
      this.start = false;
      this.mark();
    }

    text(text, node, offset, white) {
      if (white === 'keep') {
        this.flush();
        this.run(text, node, offset);
        this.start = /\s$/.test(text);
        return;
      }
      const word = (from, to) => {
        if (from >= to) return;
        this.flush();
        this.run(text.slice(from, to), node, offset + from);
        this.start = false;
      };
      // 字和字之間的單一空格不用特別處理，連著一起放
      let done = 0;
      for (const m of text.matchAll(/[ \t\n\r\f]{2,}|[\t\n\r\f]|^ | $/g)) {
        word(done, m.index);
        done = m.index + m[0].length;
        if (white === 'lines' && m[0].includes('\n')) this.line();
        else if (!this.start && !this.space) this.space = { node, offset: offset + m.index };
      }
      word(done, text.length);
    }

    finish() {
      this.string = this.parts.join('');
      this.parts = null;
    }

    /** 字串的第 `k` 個字在第幾段 */
    segment(k) {
      let lo = 0;
      let hi = this.flat.length;
      while (lo < hi) {
        const mid = (lo + hi) >> 1;
        if (this.flat[mid] <= k) lo = mid + 1; else hi = mid;
      }
      return lo - 1;
    }

    /** 節點裡的位置 → 字串裡的位置；找不到是 -1 */
    locate(node, offset) {
      let i = this.first.get(node);
      if (i === undefined) return -1;
      for (; i < this.flat.length && this.node[i] === node; i++) {
        if (offset < this.offset[i] + this.source[i]) {
          const inside = this.size[i] === this.source[i] ? Math.max(0, offset - this.offset[i]) : 0;
          return this.flat[i] + inside;
        }
      }
      // 在這個節點的最後面，等於下一段的開頭
      return i < this.flat.length ? this.flat[i] : -1;
    }

    /** 第 `k` 個字在頁面上原本的寫法（連同後面的附加符號） */
    raw(k) {
      const i = this.segment(k);
      const node = this.node[i];
      const all = this.values.get(node) ?? node.data;
      const from = this.offset[i] + (this.size[i] === this.source[i] ? k - this.flat[i] : 0);
      return /^[^][\u0300-\u036f]*/u.exec(all.slice(from, from + 8))?.[0].normalize('NFC').toLowerCase();
    }
  }

  function frameDocument(el) {
    try { return el.contentDocument; } catch (_) { return null; } // 別的網站的 iframe 看不到
  }

  // 用訊息而不是計時器讓出主執行緒：計時器在背景視窗會被拖慢
  const channel = new MessageChannel();
  let wake = [];
  channel.port1.onmessage = () => { const all = wake; wake = []; all.forEach((f) => f()); };
  const pause = () => new Promise((f) => { wake.push(f); channel.port2.postMessage(0); });

  async function flatten(out) {
    let since = performance.now();
    let busy = 0;
    let steps = 0;
    /** 時間到了就讓出主執行緒；回傳還要不要繼續 */
    const breathe = async () => {
      const used = performance.now() - since;
      if (used >= SLICE) {
        busy += used;
        await pause();
        since = performance.now();
      }
      if (out.stopped) return false;
      if (busy > MAX_BUSY || out.length > MAX_CHARS) out.more = true;
      return !out.more;
    };

    const documents = [document];
    while (documents.length) {
      const doc = documents.pop();
      const root = documentElement(doc);
      if (!root) continue;
      out.docs.push(doc);
      out.watch(doc);
      out.line();
      const body = bodyOf(doc);
      const frames = [];
      const stack = [{ node: root, up: { visible: false, clip: false, white: '' } }];
      while (stack.length) {
        if (++steps % 32 === 0 && !(await breathe())) return;
        const { node, up, siblings, leave } = stack.pop();
        if (leave) {
          if (leave === 'line') {
            out.line();
          } else {
            out.space = null;
            out.start = false;
          }
          continue;
        }
        if (siblings) {
          const next = nextSibling(node);
          if (next) stack.push({ node: next, up, siblings });
        }
        const type = nodeType(node);
        if (type === 3 || type === 4) {
          if (!up.visible || up.clip) continue;
          const data = node.data;
          if (data.length <= CHUNK) {
            out.text(data, node, 0, up.white);
            continue;
          }
          for (let from = 0; from < data.length;) {
            let to = Math.min(from + CHUNK, data.length);
            if (/[\ud800-\udbff]/.test(data[to - 1])) to++; // 不要切在一個字中間
            out.text(data.slice(from, to), node, from, up.white);
            from = to;
            if (!(await breathe())) return;
          }
          continue;
        }
        if (type !== 1) continue;

        const name = localName(node);
        if (HIDDEN.has(name)) continue;
        if (SVG_HIDDEN.has(name) && namespaceURI(node) === 'http://www.w3.org/2000/svg') continue;
        const cs = getComputedStyle(node);
        const display = cs.display;
        if (!display || display === 'none') continue;
        const visible = cs.visibility === 'visible';
        const flow = cs.position !== 'absolute' && cs.position !== 'fixed';
        const top = node === body || node === root;
        const clip = (up.clip && flow) || (!top && clips(node, cs, display));

        if (REPLACED.has(name)) {
          if (visible) out.cut();
          if (visible && !clip && /frame$/.test(name)) frames.push(node);
          continue;
        }
        if (name === 'textarea' || name === 'input') {
          if (visible) out.cut();
          if (visible && !clip && (name === 'textarea' || TEXT_INPUT.test(node.type))) {
            const value = node.value;
            out.values.set(node, value);
            out.text(value, node, 0, 'keep');
            out.cut();
          }
          continue;
        }
        if (SEPARATED.has(name) || attribute(node, 'role') === 'img') {
          if (visible) out.cut();
        }

        const space = cs.whiteSpace;
        const white = /^(pre-line|preserve-breaks)/.test(space) ? 'lines' : /^(pre|break-spaces)/.test(space) ? 'keep' : '';
        const state = { visible, clip, white };
        if (BLOCK.test(display) && flow && cs.cssFloat === 'none' && node !== body) {
          out.line();
          stack.push({ leave: 'line' });
        } else if (BOX.test(display) && !top) {
          // 浮動、絕對定位、inline-block：不換行，但裡面開頭和結尾的空白不顯示
          out.flush();
          out.start = true;
          stack.push({ leave: 'box' });
        }

        if (cs.contentVisibility === 'hidden' && !(REVEALS && /^until-found$/i.test(attribute(node, 'hidden') ?? ''))) continue;
        const shadow = shadowRoot(node);
        if (shadow) {
          out.roots.push(shadow);
          out.watch(shadow);
        }
        const slotted = name === 'slot' ? node.assignedNodes() : [];
        if (slotted.length) {
          for (const child of slotted.reverse()) stack.push({ node: child, up: state });
          continue;
        }
        let child = firstChild(shadow ?? node);
        if (name === 'details' && !shadow && !REVEALS && attribute(node, 'open') === null) {
          while (child && !(nodeType(child) === 1 && localName(child) === 'summary')) child = nextSibling(child);
          if (child) stack.push({ node: child, up: state });
        } else if (child) {
          stack.push({ node: child, up: state, siblings: true });
        }
      }
      // WebKit 先找完一個頁面，再照順序找裡面的 iframe
      for (const el of frames.reverse()) {
        const inner = frameDocument(el);
        if (!inner) continue;
        out.frames.push([el, inner]);
        documents.push(inner);
      }
    }
  }

  // ---------- 數 ----------

  function matches(text, { text: needle, need }, at) {
    // 不能只找到一個表情符號的一部分（👨‍👩‍👧 裡的 👨、👍🏽 裡的 👍）
    const next = text.string.codePointAt(at + needle.length);
    if (next === 0x200d || (next >= 0x1f3fb && next <= 0x1f3ff) || text.string[at - 1] === '\u200d') return false;
    for (const [i, exact] of need) if (text.raw(at + i) !== exact) return false;
    return true;
  }

  /** 目前選取的文字開頭在字串裡的位置；不知道是 -1 */
  function selected(text) {
    for (const doc of text.docs) {
      const selection = selectionOf(doc);
      if (!selection || !selection.rangeCount) continue;
      let range = null;
      if (text.roots.length && selection.getComposedRanges) {
        // Safari 17 的參數是一個一個的 ShadowRoot，之後才改成現在的寫法
        try { range = selection.getComposedRanges({ shadowRoots: text.roots })[0]; } catch (_) {
          try { range = selection.getComposedRanges(...text.roots)[0]; } catch (_) {}
        }
      }
      range ??= selection.getRangeAt(0);
      const { startContainer: node, startOffset: offset, collapsed } = range;
      if (nodeType(node) !== 3 && nodeType(node) !== 4) {
        // 選在輸入欄位裡面時，外面看到的是「欄位的前面」
        const field = childNodes(node)[offset];
        if (!text.values.has(field) || field.selectionStart === null || field.selectionStart === field.selectionEnd) continue;
        return text.locate(field, field.selectionStart);
      }
      if (!collapsed) return text.locate(node, offset);
    }
    return -1;
  }

  let latest = null;
  let text = null;
  let building = null;
  let idle = null;

  function stop() {
    latest = null;
    if (text) {
      text.stopped = true;
      text.observer.disconnect();
    }
    text = building = null;
  }

  /** 一個字一個字打的時候頁面沒有變，所以攤平一次就好；還在攤平時大家等同一次。 */
  async function current() {
    if (!building && (!text || !text.usable())) {
      if (text) text.observer.disconnect();
      const next = new Text();
      text = next;
      building = flatten(next).then(() => {
        next.finish();
        if (text === next) building = null;
      });
      building.catch(() => { if (text === next) stop(); });
    }
    const mine = text;
    await building;
    return mine;
  }

  /** 回傳 { index, total, more }；數不到、或已經有更新的查詢時是 null。index 是 0 表示不知道是第幾個。 */
  async function count(seq, query) {
    latest = seq;
    clearTimeout(idle);
    idle = setTimeout(stop, IDLE);
    const needle = foldQuery(query);
    if (!needle.text || needle.text.includes('\n')) return null;
    const page = await current();
    if (latest !== seq) return null;

    const at = selected(page);
    const size = needle.text.length;
    let total = 0;
    let index = 0;
    let near = 0;
    let more = page.more;
    for (let k = 0; (k = page.string.indexOf(needle.text, k)) >= 0;) {
      if (!matches(page, needle, k)) {
        k++;
        continue;
      }
      if (total === MAX_HITS) {
        more = true;
        break;
      }
      total++;
      if (k <= at) {
        index = total;
        near = k;
      }
      k += size;
    }
    // 選取的地方不是要找的字，或在沒數到的部分：不知道是第幾個。
    // 不要求剛好對上：「哈哈哈」往回找「哈哈」時會選到後兩個字，算第一個
    if (at < 0 || at >= near + size || !page.string.startsWith(needle.text, at) || !matches(page, needle, at)) index = 0;
    if (!total || (!index && !more)) return null;
    return { index, total, more };
  }

  globalThis[KEY] = { count, stop };
})();
