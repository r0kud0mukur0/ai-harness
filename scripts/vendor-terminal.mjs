import { mkdir, copyFile, access } from 'node:fs/promises';
const root = new URL('../web/', import.meta.url);
await mkdir(new URL('vendor/', root), { recursive: true });
for (const [source, target] of [
  ['@xterm/xterm/lib/xterm.mjs','xterm.mjs'],
  ['@xterm/xterm/css/xterm.css','xterm.css'],
  ['@xterm/xterm/LICENSE','xterm-LICENSE'],
  ['@xterm/addon-fit/lib/addon-fit.mjs','addon-fit.mjs'],
  ['@xterm/addon-fit/LICENSE','addon-fit-LICENSE'],
]) await copyFile(new URL('node_modules/'+source, root), new URL('vendor/'+target, root));
// The public export contains only the web client.
const hasNative = await access(new URL('../ios/Harness/',root)).then(()=>true,()=>false);
if (hasNative) {
const native = new URL('../ios/Harness/TerminalResources/', root);
await mkdir(native, { recursive: true });
for (const [source,target] of [
  ['@xterm/xterm/lib/xterm.js','xterm.js'],
  ['@xterm/xterm/css/xterm.css','xterm.css'],
  ['@xterm/xterm/LICENSE','xterm-LICENSE.txt'],
  ['@xterm/addon-fit/lib/addon-fit.js','addon-fit.js'],
  ['@xterm/addon-fit/LICENSE','addon-fit-LICENSE.txt'],
]) await copyFile(new URL('node_modules/'+source,root),new URL(target,native));

}
