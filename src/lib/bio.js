/** Safe DOMParser-based parser for Spotify artist biography HTML into a closed node tree. */

const BLOCK = new Set(["P", "DIV"]);
const STRONG = new Set(["B", "STRONG"]);
const EMPHASIS = new Set(["I", "EM"]);
const ROUTES = { artist: "artist", album: "album", playlist: "playlist" };
const SPOTIFY_URI = /^spotify:(artist|album|playlist):([A-Za-z0-9]{22})$/;

function classifyHref(raw) {
  const href = String(raw ?? "").trim();
  const uri = SPOTIFY_URI.exec(href);
  if (uri) return { kind: "route", route: ROUTES[uri[1]], id: uri[2] };
  const web = /^https?:\/\/open\.spotify\.com\/(artist|album|playlist)\/([A-Za-z0-9]{22})/.exec(href);
  if (web) return { kind: "route", route: ROUTES[web[1]], id: web[2] };
  if (/^https?:\/\//i.test(href)) return { kind: "external", href };
  return null;
}

function convert(node, out) {
  if (node.nodeType === 3) {
    if (node.nodeValue) out.push({ kind: "text", value: node.nodeValue });
    return;
  }
  if (node.nodeType !== 1) return;
  const tag = node.tagName;
  if (tag === "BR") { out.push({ kind: "break" }); return; }

  const children = [];
  for (const child of node.childNodes) convert(child, children);
  if (!children.length && !BLOCK.has(tag)) return;

  if (tag === "A") {
    const target = classifyHref(node.getAttribute("href"));
    if (target) out.push({ ...target, children });
    else out.push(...children);
  } else if (BLOCK.has(tag)) {
    out.push({ kind: "paragraph", children });
  } else if (STRONG.has(tag) || EMPHASIS.has(tag)) {
    out.push({ kind: "emphasis", strong: STRONG.has(tag), children });
  } else {
    out.push(...children);
  }
}

export function parseBiography(source) {
  const text = String(source ?? "").trim();
  if (!text) return [];
  try {
    const parsed = new DOMParser().parseFromString(text, "text/html");
    const nodes = [];
    for (const child of parsed.body.childNodes) convert(child, nodes);
    return nodes;
  } catch {
    return [{ kind: "text", value: text }];
  }
}
