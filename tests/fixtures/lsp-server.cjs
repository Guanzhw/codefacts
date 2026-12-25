// A protocol/lifecycle fixture, never evidence of real Python language support.
'use strict';
const fs = require('node:fs');
const { spawn } = require('node:child_process');
const { fileURLToPath } = require('node:url');

const mode = process.env.CODEFACTS_TEST_LSP_MODE;
const audit = process.env.CODEFACTS_TEST_LSP_AUDIT;
const heartbeat = process.env.CODEFACTS_TEST_LSP_HEARTBEAT;
const record = (event) => fs.appendFileSync(audit, JSON.stringify(event) + '\n');
const send = (message) => {
  const body = JSON.stringify({ jsonrpc: '2.0', ...message });
  process.stdout.write(`Content-Length: ${Buffer.byteLength(body)}\r\n\r\n${body}`);
};
record({ event: 'started', pid: process.pid });
let initialization;
const replies = new Map();
const documents = new Map();
let blocked = false;
let ready = false;
let bytes = Buffer.alloc(0);

if (mode === 'blocked-write' || mode === 'cleanup-tree') {
  // Ordinary inherited process-group membership matters: cleanup must include
  // this descendant, not just the npm-style launcher and server parent.
  const child = spawn(process.execPath, ['-e', `
    const fs = require('node:fs');
    const file = process.argv[1];
    fs.appendFileSync(file, 'tick\\n');
    setInterval(() => fs.appendFileSync(file, 'tick\\n'), 40);
  `, heartbeat], { stdio: 'ignore' });
  record({ event: 'descendant', pid: child.pid });
}

function initialized() {
  send({ id: initialization.id, result: { capabilities: {
    ...(mode.startsWith('prime-node') ? {executeCommandProvider: {commands:['typescript.tsserverRequest']}} : {}),
    definitionProvider: mode.startsWith('prime-'),
    typeDefinitionProvider: mode.startsWith('prime-pyroute-guard'),
    implementationProvider: mode.startsWith('prime-impl'),
    referencesProvider: mode !== 'unsupported', positionEncoding: 'utf-16',
  } } });
  if (mode === 'blocked-write') {
    blocked = true;
    process.stdin.pause();
    setInterval(() => {}, 1000);
  }
}

function handle(message) {
  if (message.method) {
    record({ event: 'request', method: message.method, id: message.id,
      settings: message.params?.settings,
      position: message.params?.position, uri: message.params?.textDocument?.uri });
  } else {
    record({ event: 'reply', ...message });
  }
  if (message.method === 'initialize') {
    initialization = message;
    const { rootUri, capabilities, workspaceFolders } = message.params;
    record({ event: 'workspace', rootUri, workspaceFolders,
      multiRoot: capabilities.workspace?.workspaceFolders });
    if (mode === 'success') {
      // Server request IDs have an independent namespace. The numeric ID here
      // intentionally collides with the pending client initialize request.
      send({ id: message.id, method: 'workspace/configuration',
        params: { items: [{ section: 'python' }, { section: 'unconfigured' }] } });
      send({ id: 'config-string', method: 'workspace/configuration',
        params: { items: [{ section: 'python.analysis' }] } });
      send({ id: 'folders', method: 'workspace/workspaceFolders', params: {} });
      send({ id: 'edit', method: 'workspace/applyEdit', params: { edit: { changes: {
        [`${message.params.rootUri}/lib.py`]: [{ range: {
          start: { line: 0, character: 0 }, end: { line: 0, character: 0 },
        }, newText: 'not allowed' }],
      } } } });
    } else initialized();
    return;
  }
  if (!message.method && mode === 'success') {
    replies.set(message.id, message);
    if (replies.size === 4) initialized();
    return;
  }
  if (message.method === 'textDocument/didOpen') {
    documents.set(message.params.textDocument.uri, message.params.textDocument.text);
    return;
  }
  if (message.method === 'textDocument/implementation') {
    const uri = [...documents.keys()].find(uri => uri.endsWith('/dispatch.ts'));
    if (mode === 'prime-impl-timeout-stale') {
      fs.appendFileSync(fileURLToPath(message.params.textDocument.uri), '// changed while checking implementations\n');
    }
    if (mode.startsWith('prime-impl-timeout')) return;
    if (mode === 'prime-impl-error') {
      send({id:message.id, error:{code:-32601,message:'unsupported'}});
      return;
    }
    const entries=documents.get(uri).trim().split('\n').map((str,line)=>{
      const character=str.indexOf('target(');
      return {uri,range:{start:{line,character},end:{line,character:character+6}}};
    });
    const result = mode === 'prime-impl-invalid' ? [entries[0],{}] :
      mode === 'prime-impl-empty' ? [] :
      mode === 'prime-impl-foreign' ? [...entries,{...entries[1], uri:'file:///outside.ts'}] :
      mode === 'prime-impl-offset' ? [...entries,{uri,range:{start:{line:0,character:1},end:{line:0,character:7}}}] :
      mode === 'prime-impl-wide' ? [...entries,{uri,range:{start:entries[1].range.start,end:{line:1,character:99}}}] :
      mode === 'prime-impl-big' ? [...entries,...Array(31).fill(entries[1])] :
      mode === 'prime-impl-reverse' ? [entries[1],entries[0],entries[1]] :
      message.params.position.character === 28 ? entries : [entries[1],entries[1]];
    send({id:message.id,result});
    return;
  }
  if (message.method === 'workspace/executeCommand' && mode.startsWith('prime-node')) {
    const [command, args, config] = message.params.arguments;
    if (message.params.command !== 'typescript.tsserverRequest' ||
        !config.expectsResult || config.executionTarget !== 0) throw new Error('bad custom request');
    const selected = [...documents.keys()].find(uri => uri.endsWith('/dispatch.ts'));
    const file = fileURLToPath(selected).replaceAll('\\','/');
    const offset = documents.get(selected).indexOf('target(') + 1;
    const d = {file,start:{line:1,offset},end:{line:1,offset:offset+6}};
    const ok = (body) => send({id:message.id,result:{type:'response',command,success:true,body}});
    if (command === 'openExternalProject') {
      if (args.typeAcquisition.enable || !args.options.noEmit ||
          args.options.moduleResolution !== 'node' || args.options.module !== 'commonjs' ||
          args.rootFiles.length !== documents.size) throw new Error('bad external project');
      record({event:'external', files:args.rootFiles.length});
      if (mode === 'prime-node-fail') send({id:message.id,error:{code:-32601,message:'unsupported'}});
      else ok(true);
      return;
    }
    if (command !== 'definition') throw new Error('unexpected tsserver command');
    record({event:'conditional',line:args.line,offset:args.offset});
    if (mode === 'prime-node-stale') fs.appendFileSync(args.file, '// changed\n');
    if (mode === 'prime-node-config') fs.writeFileSync(require('node:path').join(require('node:path').dirname(file),'tsconfig.json'), '{}\n');
    if (mode === 'prime-node-bad') {
      send({id:message.id,result:{type:'response',command:'references',success:true,body:[d]}});
      return;
    }
    if (mode === 'prime-node-hang') return;
    if (args.line === 2 || mode === 'prime-node-shift') d.start.offset++;
    if (args.line === 3) d.file = file + '.other';
    ok(args.line === 4 ? [d,d] : [d]);
    return;
  }
  if (mode.startsWith('prime-pyroute-guard') &&
      (message.method === 'textDocument/typeDefinition' ||
       (message.method === 'textDocument/definition' && message.params.textDocument.uri.endsWith('/start.py') && message.params.position.line === 1))) {
    const file=[...documents.keys()].find(x=>x.endsWith('/choice.py'));
    const pos=message.params.position;
    const src=documents.get(message.params.textDocument.uri).split('\n')[pos.line].slice(pos.character);
    const tgt=documents.get(file).split('\n');
    const line=tgt.findIndex(s=>s.includes('class Kind'));
    const column=tgt[line].indexOf('Kind') + (mode.endsWith('-shift')?1:0);
    const where={uri:file,range:{start:{line,character:column},end:{line,character:column+4}}};
    let eligible = message.params.textDocument.uri.endsWith('/start.py') &&
      (message.method.endsWith('typeDefinition')?src.startsWith('box.hop('):src.startsWith('Kind)'));
    if (eligible && mode.endsWith('-edit')) fs.appendFileSync(fileURLToPath(file),'# edit\n');
    send({id:message.id,result:eligible?[where]:[]});
    return;
  }
  if (message.method === 'textDocument/definition') {
    if (mode === 'prime-rank-fail') {
      send({id:message.id,error:{code:-32603,message:'stopped'}});
      return;
    }
    if (mode.startsWith('prime-rank')) {
      const file = [...documents.keys()].find(k => k.endsWith('/b.ts'));
      const character = documents.get(file).indexOf('target(') + Number(mode.endsWith('shift'));
      const loc = {uri:file,range:{start:{line:0,character},end:{line:0,character:character+6}}};
      const use = message.params.textDocument.uri.endsWith('/zzz.ts') && !mode.endsWith('empty');
      send({id:message.id,result:use ? [loc] : []});
      return;
    }
    if (mode.startsWith('prime-scoped-files')) {
      const at = file => {
        const uri = [...documents.keys()].find(x => x.endsWith('/' + file));
        const text = documents.get(uri);
        const position = text.indexOf('target(');
        const prefix = text.slice(0,position).split('\n');
        const start = {line:prefix.length-1, character:prefix.at(-1).length};
        return {uri,range:{start,end:{line:start.line,character:start.character+6}}};
      };
      const python = mode.includes('python');
      const left = at(python?'a.py':'a.ts');
      const right = mode === 'prime-scoped-files-unlisted'
        ? {...left,uri:new URL('b.ts',left.uri).href}
        : at(python?'b.py':'b.ts');
      const {line, character} = message.params.position;
      const other = {...right,uri:'file:///outside.ts'};
      if (mode === 'prime-scoped-files-spread') {
        send({id:message.id,result:line === 5 ? [right]:[left]});
        return;
      }
      if (mode === 'prime-scoped-files-stop' && line === 2) {
        send({id:message.id,error:{code:-32603,message:'stopped'}});
        return;
      }
      if (!ready && mode.endsWith('-edit')) {
        ready = true;
        const p = fileURLToPath(right.uri);
        const old = fs.statSync(p);
        fs.writeFileSync(p, fs.readFileSync(p,'utf8').replace('class B','class C'));
        fs.utimesSync(p,old.atime,old.mtime);
      }
      const result = line === 1 ? (character < 13?[left]:[right]) :
        line === 2 ? [left,right] : line === 3 ? [other] : line === 4 ?
        [{...right,range:{...right.range,end:{line:right.range.end.line, character:right.range.end.character+1}}}] : [];
      send({id:message.id,result});
      return;
    }
    if (mode.startsWith('prime-pyroute')) {
      const source = message.params.textDocument.uri;
      const {line,character} = message.params.position;
      const token = documents.get(source).split('\n')[line].slice(character).match(/^\w+/)?.[0];
      const at = file => {
        const uri = [...documents.keys()].find(x => x.endsWith('/'+file));
        const col = documents.get(uri).split('\n')[1].indexOf(token+'(');
        const left = col + (mode==='prime-pyroute-shift' ? 1 : 0);
        return {uri,range:{start:{line:1,character:left},end:{line:1,character:left+token.length}}};
      };
      let result = [];
      if (token==='hop' && /\/(?:test_)?start\.py$/.test(source)) result=[at('relay.py')];
      if (token==='finish' && source.endsWith('/relay.py')) {
        const right=at('end.py'), wrong=at('shadow.py');
        if (mode==='prime-pyroute-edit') fs.appendFileSync(fileURLToPath(right.uri), '# changed\n');
        if (mode==='prime-pyroute-config')
          fs.writeFileSync(fileURLToPath(new URL('pyproject.toml', right.uri)), '[tool.pyright]\n');
        result=mode==='prime-pyroute-many' ? [right,wrong] : mode==='prime-pyroute-other' ? [wrong] : [right];
      }
      send({id:message.id,result});
      return;
    }
    if (mode.startsWith('prime-chain')) {
      const source = message.params.textDocument.uri;
      const {line,character} = message.params.position;
      const token = documents.get(source).split('\n')[line].slice(character).match(/^\w+/)?.[0];
      const at = (file, name) => {
        const uri = [...documents.keys()].find(x => x.endsWith('/'+file));
        const column = documents.get(uri).indexOf(name+'(');
        const start = {line:0, character:column};
        return {uri, range:{start,end:{line:0,character:column+name.length}}};
      };
      if (mode.startsWith('prime-chain-partial')) {
        const file=token==='open'?(mode.endsWith('mismatch')?'mid.ts':'entry.ts'):'lib.js';
        send({id:message.id,result:[at(file,token)]});
        return;
      }
      const right = at(mode==='prime-chain-bare'?'lib.js':'sink.ts','finish');
      const wrong = at('other.ts','finish');
      let result = [];
      if (token==='open' && source.endsWith('/entry.ts')) result = [at('mid.ts','open')];
      if (token==='finish' && source.endsWith('/mid.ts')) {
        if (mode==='prime-chain-fail') {
          send({id:message.id,error:{code:-32603,message:'unavailable'}});
          return;
        }
        if (mode==='prime-chain-stale') fs.appendFileSync(fileURLToPath(right.uri),'// stale\n');
        if (mode==='prime-chain-new') fs.writeFileSync(fileURLToPath(new URL('new.ts',right.uri)),'export const added=1\n');
        if (mode==='prime-chain-config') fs.writeFileSync(fileURLToPath(new URL('tsconfig.json',right.uri)),'{}\n');
        if (mode==='prime-chain-lost') fs.writeFileSync(fileURLToPath(right.uri),Buffer.from([255]));
        if (mode==='prime-chain-shift') right.range.end.character++;
        result = mode==='prime-chain-ambiguous' ? [right,wrong] :
          mode==='prime-chain-pair' && documents.get(source).slice(character-2,character)==='b.' ? [wrong] :
          mode==='prime-chain-homonym' ? [wrong] : [right];
      }
      send({id:message.id,result});
      return;
    }
    if (mode.startsWith('prime-change')) {
      const ok = result => send({id:message.id,result});
      const uri = [...documents.keys()].find(x => x.endsWith('/lib.py'));
      const caller = message.params.textDocument.uri;
      const {character} = message.params.position;
      const line = character === 43 ? 3 : 1;
      const at = (col) => ({uri,range:{start:{line,character:col},end:{line,character:col+6}}});
      if (!ready && (mode==='prime-change-edit'||mode==='prime-change-decl')) {
        ready=true;
        fs.appendFileSync(fileURLToPath(mode==='prime-change-edit'?caller:uri), '# changed\n');
      }
      if (mode==='prime-change-new' && !ready) {
        ready=true;
        fs.writeFileSync(fileURLToPath(new URL('new.py',uri)), 'class Another: pass\n');
      }
      if (mode==='prime-change-error') {
        send({id:message.id,error:{code:-32603,message:'unavailable'}});
        return;
      }
      if (mode==='prime-change-ambiguous') ok([at(8), at(30)]);
      else if (mode==='prime-change-offby'||character===31) ok(at(9));
      else ok([at(8)]);
      return;
    }
    if (mode.startsWith('prime-python')) {
      const uri = [...documents.keys()].find(x => x.endsWith('/lib.py'));
      const caller = message.params.textDocument.uri;
      const {line,character} = message.params.position;
      const at = (line, character=8) => ({uri,range:{start:{line,character},end:{line,character:character+6}}});
      if (line === 2 && mode.startsWith('prime-python-hang')) {
        if (mode === 'prime-python-hang-edit') fs.appendFileSync(fileURLToPath(caller), '# changed\n');
        return;
      }
      if (mode === 'prime-python-last-error' && line === 3 && character === 18) {
        send({id:message.id,error:{code:-32603,message:'unavailable'}});
        return;
      }
      if (!ready && (mode === 'prime-python-edit' || mode === 'prime-python-decl')) {
        ready = true;
        fs.appendFileSync(fileURLToPath(mode === 'prime-python-edit' ? caller : uri), '# changed\n');
      }
      if (mode === 'prime-python-all') {
        send({id:message.id,result:[at(line === 64 ? 3 : 1)]});
        return;
      }
      if (mode.startsWith('prime-python-pair')) {
        const result = line === 75 ? [at(3)] : line >= 73 ? [at(1)] : [];
        send({id:message.id,result});
        return;
      }
      const result = line === 1 ? [at(character === 14 ? 1 : 3)]
        : line === 2 ? (character === 6 ? [at(1),at(3)] : [])
        : character === 6 ? [{...at(1), uri:caller}] : [at(1,9)];
      send({id:message.id,result});
      return;
    }
    if (mode.startsWith('prime-folder-')) {
      const caller = message.params.textDocument.uri;
      const { line, character } = message.params.position;
      const value = documents.get(caller).split(/\r?\n/)[line];
      if (!value.slice(character).startsWith('./pkg')) {
        send({id:message.id,result:null});
        return;
      }
      const file = [...documents.keys()].find(uri => uri.endsWith('/pkg/index.ts'));
      const uri = mode === 'prime-folder-file' ? file : file.replace(/\/index\.ts$/, '');
      const p = {line:0, character:0};
      const loc = {uri, range:{start:p,end:p}};
      if (mode === 'prime-folder-edit') {
        fs.appendFileSync(fileURLToPath(caller), '// changed during import lookup\n');
      }
      if (mode === 'prime-folder-timeout') return;
      if (mode === 'prime-folder-error') {
        send({id:message.id, error:{code:-32601,message:'unsupported'}});
        return;
      }
      const result = mode === 'prime-folder-many' ? [loc,loc] :
        mode === 'prime-folder-other' ? [{...loc,uri:uri+'-other'}] :
        mode === 'prime-folder-null' ? null : [loc];
      send({id:message.id,result});
      return;
    }
    const selected = [...documents.keys()].find(uri => uri.endsWith('/dispatch.ts'));
    const character = documents.get(selected).indexOf('target(');
    const range = {start: {line: 0, character}, end: {line: 0, character: character+6}};
    const match = {uri: selected, range};
    const other = {uri: selected, range: {...range, start: {line: 0, character: character-1}}};
    const line = message.params.position.line;
    const col = message.params.position.character;
    if (mode.startsWith('prime-node')) {
      send({id:message.id, result: line === 5 ? [match] : []});
      return;
    }
    if (mode === 'prime-relay') {
      const uri = [...documents.keys()].find(x => x.endsWith('/alternative.ts'));
      const token = documents.get(uri).indexOf('target(');
      const at = {uri,range:{start:{line:0,character:token},end:{line:0,character:token+6}}};
      send({id:message.id,result:[message.params.textDocument.uri.endsWith('/caller.ts') ? at : match]});
      return;
    }
    if (mode.startsWith('prime-counter')) {
      const uri = [...documents.keys()].find(x => x.endsWith('/alternative.ts'));
      const token = documents.get(uri).split('\n')[1].indexOf('target(');
      const start = {line:1,character:token};
      const at = {uri,range:{start,end:{line:1,character:token+6}}};
      if (!ready && mode === 'prime-counter-stale') {
        ready = true;
        fs.appendFileSync(fileURLToPath(uri), '// changed during definition lookup\n');
      }
      const result = line === 0 ? [match] :
        line === 1 || line === 7 ? [at] :
        line === 2 ? [match, at] :
        line === 3 ? [{...at,uri:'file:///unindexed.ts'}] :
        line === 4 ? [{...at, range:{start: {...start, character:token-1},end:at.range.end}}] :
        line === 5 ? [{uri,range:{start:{line:2,character:6},end:{line:2,character:12}}}] : null;
      send({id:message.id,result});
      return;
    }
    if (mode === 'prime-stale' && !ready) {
      ready = true;
      fs.appendFileSync(fileURLToPath(selected), '// edited during review\n');
    }
    if (mode.startsWith('prime-group')) {
      const second = documents.get(selected).split('\n')[1].indexOf('target(');
      const rhs = {uri:selected,range:{start:{line:1,character:second},end:{line:1,character:second+6}}};
      send({id:message.id,result:[line%2 ? match : rhs]});
      return;
    }
    if (mode === 'prime-siblings' || mode.startsWith('prime-impl')) {
      const otherLine = documents.get(selected).split('\n')[1];
      const second = otherLine.indexOf('target(');
      const b = {uri:selected,range:{start:{line:1,character:second},end:{line:1,character:second+6}}};
      const result = line === 0 ? (col < 35 ? [match] : [b]) :
        line === 1 ? [match, b] : line === 2 ? [other] : null;
      send({id:message.id,result});
    } else if (mode === 'prime-mixed' || mode === 'prime-edited') {
      const caller = message.params.textDocument.uri;
      if (mode === 'prime-edited' && !ready && caller.endsWith('/caller.ts')) {
        ready = true;
        fs.appendFileSync(fileURLToPath(caller), '// changed during definition lookup\n');
      }
      const result = caller.endsWith('/decoy.ts') ? [other] :
        line === 2 ? null : col === 25 ? [match] : col === 36 ? [other] :
        col === 47 ? [match, other] : col === 58 ? [] : col === 69 ? [{}] : [other];
      send({id:message.id, result});
    } else if (mode === 'prime-empty') {
      send({id:message.id, result:line === 0 ? null : []});
    } else if (mode === 'prime-last') {
      send({id:message.id, result:[message.params.textDocument.uri === selected && line === 68 ? match : other]});
    } else if (mode === 'prime-budget-interrupt' && line === 4) {
      send({id:message.id,error:{code:-32603,message:'stopped'}});
    } else if (mode === 'prime-budget' || mode === 'prime-shift' || mode === 'prime-budget-interrupt') {
      send({id:message.id, result:[message.params.textDocument.uri === selected ? match : other]});
    } else if (mode === 'prime-error') {
      send({ id: message.id, error: { code: -32601, message: 'unsupported' } });
    } else {
      // Sibling token, multi-target lookup and missing lookups must not count.
      const result = line === 0 && col < 35 ? [match] : line === 1 ? [match, other] :
        line === 2 ? null : line === 3 ? {targetUri:selected, targetSelectionRange:range} : [other];
      send({ id: message.id, result });
    }
    return;
  }
  if (message.method !== 'textDocument/references') return;
  if (mode === 'cleanup-tree' && !fs.existsSync(heartbeat)) {
    // Return only after the descendant has actually run.
    setTimeout(() => handle(message), 10);
    return;
  }
  if (mode === 'error') {
    send({ id: message.id, error: { code: -32603, message: 'fixture reference failure',
      data: { ignored: 'x'.repeat(100_000) } } });
    return;
  }
  const selected = message.params.textDocument.uri;
  const location = (uri, line, character) => ({ uri, range: {
    start: { line, character }, end: { line, character: character + 6 },
  } });
  if (mode.startsWith('prime-python-pair')) {
    const usage = [...documents.keys()].find(x => x.endsWith('/other.py'));
    // Include a false lead. It must not validate without a definition.
    const hint = message.params.position.line === 1 ? (mode.endsWith('-shift') ? [73,74] : [72,73,74]) : [75];
    send({id:message.id,result:hint.map(line => location(usage, line, 6))});
    return;
  }
  let locations = [];
  for (const [uri, text] of documents) {
    const lines = text.split(/\r\n|\n/);
    for (let line = 0; line < lines.length; line++) {
      if (lines[line].startsWith('#') || lines[line].startsWith('from ')) continue;
      // Distinguish a child lookup from the follow-up parent request.
      if (mode === 'override' && uri === selected && message.params.position.line !== 1) continue;
      const character = mode === 'override' ? lines[line].lastIndexOf('target(') : lines[line].indexOf('target(');
      if (character >= 0) locations.push(location(uri, line, character));
    }
  }
  if (mode === 'out-of-bounds') locations = [location(selected, 999, 0)];
  if (mode === 'surrogate') {
    const [uri, text] = [...documents].find(([, text]) => text.includes('note ='));
    const line = text.split(/\r\n|\n/)[1];
    locations = [location(uri, 1, line.indexOf('😀') + 1)];
  }
  if (mode === 'changed-source') {
    // This explicit adversarial fixture is confined to its temporary project.
    // It tests that a provider cannot attach an old indexed hash to new bytes.
    fs.appendFileSync(fileURLToPath(selected), '# changed during query\r\n');
  }
  if (mode === 'prime-shift' || mode === 'prime-group-shift') locations = locations.filter(l => l.range.start.line !== 2);
  record({ event: 'references', count: locations.length });
  if (mode === 'prime-late') {
    // Start the definition checks 600 ms before the 5 s batch cutoff.
    // The client reserves 100 ms for revalidation and either 1 s on
    // Windows or 250 ms on Unix for process-tree cleanup. In both cases
    // the reply arrives too late for the old 4 s budget.
    const cleanup = process.platform === 'win32' ? 1000 : 250;
    const delay = 5000 - cleanup - 100 - 600;
    setTimeout(() => send({ id: message.id, result: locations }), delay);
    return;
  }
  send({ id: message.id, result: locations });
}

process.stdin.on('data', (chunk) => {
  if (blocked) return;
  bytes = Buffer.concat([bytes, chunk]);
  while (!blocked) {
    const headerEnd = bytes.indexOf('\r\n\r\n');
    if (headerEnd < 0) return;
    const match = /Content-Length: (\d+)/i.exec(bytes.subarray(0, headerEnd).toString());
    if (!match) process.exit(2);
    const end = headerEnd + 4 + Number(match[1]);
    if (bytes.length < end) return;
    const message = JSON.parse(bytes.subarray(headerEnd + 4, end));
    bytes = bytes.subarray(end);
    handle(message);
  }
});
