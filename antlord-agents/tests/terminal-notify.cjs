const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const { Terminal } = require('../web/xterm.js');

// 用插件自带的 xterm 解析 ANSI，替换页面挂载和 OpenIDEA 消息桥。
function page(t, action = '─ Ask ─', program = 'mcode') {
  const term = new Terminal({ cols: 90, rows: 24 });
  t.after(() => term.dispose());
  const sent = [];
  let receive;
  const element = { hidden: true, addEventListener() {} };
  const window = { addEventListener() {}, openidea: {
    postMessage(raw) { sent.push(JSON.parse(raw)); },
    onMessage(fn) { receive = msg => fn(JSON.stringify(msg)); },
  }};
  const html = fs.readFileSync(require.resolve('../web/terminal.html'), 'utf8');
  const source = html.split('<script>')[1].split('</script>')[0];
  const script = source.slice(0, source.indexOf('  boot().catch')) +
    'state.terminal = term; state.params = {}; term.onData(sendInput); })();';
  vm.runInNewContext(script, { window, document: { ...element, getElementById: () => element },
    navigator: {}, TextEncoder, term, crypto: globalThis.crypto });
  receive({ op: 'terminal-launch', program, action_pattern: action });
  function write(data) {
    receive({ op: 'pty-data', data, sessionId: 'main' });
    return new Promise(resolve => term.write('', resolve));
  }
  return { write, receive, term, input: data => term.input(data),
    events: () => sent.filter(m => ['needs-action','task-done'].includes(m.op)),
    starts: () => sent.filter(m => m.op === 'session-input') };
}
const clear = '\x1b[H\x1b[2J';
const answer = '✔ Answers sent\r\n问题一   Others: 再来\r\n';
const header = '╭─ \x1b[36mAsk\x1b[0m ───── 1 of 1 ─╮\r\n';
const ask = header + '│ 单选题\r\n│ 问题一\r\n│ › Other…\r\n│ ↑↓ move\r\n';
const edit = header + '│ 单选题\r\n│ 问题一\r\n│ \r\n│ Type your answer · Enter send · Esc back\r\n';

test('Other…、空回车、输入、重排与延迟回执不能重复开启同一个 Ask', async t => {
  const p = page(t);
  p.input('提问'); p.input('\r');
  await p.write(clear + answer + ask);
  assert.equal(p.events().length, 1);
  p.input('\x1b[B'); p.input('\r');
  await p.write(clear + answer + edit);
  assert.equal(p.events().length, 1);
  p.input('\r'); p.input('再来');
  p.receive({ op: 'notify-watching', watching: true });
  p.term.resize(65, 22);
  await p.write(clear + answer + edit);
  assert.equal(p.starts().length, 1);
  assert.equal(p.events().length, 1);
  p.input('\r');
  await p.write(clear + answer + answer + ask);
  assert.equal(p.starts().length, 2);
  assert.equal(p.events().length, 2);
  assert.notEqual(p.events()[0].turn, p.events()[1].turn);
});

test('重放中的光标查询、焦点和方向键不触发通知，提交后立即匹配相同完成词', async t => {
  const p = page(t, '');
  await p.write('\x1b[6nCompleted in 2s\r\n' + ask);
  p.input('\x1b[I'); p.input('\x1bOB');
  await p.write(clear + 'Completed in 2s\r\n');
  assert.equal(p.starts().length, 0);
  assert.equal(p.events().length, 0);
  for (let n = 1; n <= 2; n++) {
    p.input('任务'); p.input('\r');
    await p.write(clear + 'COMPLE'); await p.write('TED IN');
    assert.equal(p.events().length, n);
    assert.equal(p.events().at(-1).op, 'task-done');
    assert.ok(p.events().at(-1).line > 0);
    p.input('\x1b[1;2R');
    await p.write(clear + 'Completed in 2s\r\n');
    assert.equal(p.events().length, n);
  }
});

test('切换 Other 时分包重绘了更早的历史回答，不算新回执', async t => {
  const p = page(t);
  p.input('提问'); p.input('\r');
  const past = answer.replace('问题一', '旧题一');
  await p.write(clear + past + ask);
  p.input('\r');
  await p.write(clear + answer.replace('问题一', '旧题二') + past);
  await p.write(edit);
  p.input('\r');
  await p.write(clear + past + past + past + edit);
  assert.equal(p.starts().length, 1);
  assert.equal(p.events().length, 1);
});

test('重连时 Ask 只重放，直接选择并发送答案后允许下一次提醒', async t => {
  const p = page(t);
  await p.write(clear + ask.replace('Other…', '选项 A'));
  p.input('\x1bOB'); p.input('\r');
  assert.equal(p.events().length, 0);
  await p.write(clear + '✔ Answ'); await p.write('ers sent\r\n问题一  选项 A\r\n');
  assert.equal(p.starts().length, 1);
  await p.write('Completed in');
  assert.equal(p.events()[0].op, 'task-done');
});

for (const mode of ['直接选项', '自定义回答']) {
  test(mode + ' 确认后立即恢复运行，回执前重绘不重报，回执后不重复恢复', async t => {
    const p = page(t);
    const choice = ask.replace('› Other…', '› 选项一\r\n│   Other…');
    p.input('开始'); p.input('\r');
    await p.write(clear + (mode === '直接选项' ? choice : ask));
    if (mode === '自定义回答') {
      p.input('\r');
      assert.equal(p.starts().length, 1);
      await p.write(clear + edit);
      p.input('再来');
      assert.equal(p.starts().length, 1);
    }
    p.input('\r');
    assert.equal(p.starts().length, 2);
    await p.write(clear + (mode === '直接选项' ? choice : edit));
    await p.write(clear + 'Thinking…');
    assert.equal(p.events().length, 1);
    await p.write(clear + answer + ask);
    assert.equal(p.starts().length, 2);
    assert.equal(p.events().length, 2);
    assert.equal(p.events()[1].turn, p.starts()[1].turn);
  });
}

test('选项没有可识别的光标时，Ask 关闭后即恢复运行，不等下一题', async t => {
  const p = page(t);
  p.input('开始'); p.input('\r');
  await p.write(clear + ask.replace('› Other…', '选项一'));
  p.input('\r');
  await p.write(clear + 'Thinking…');
  assert.equal(p.starts().length, 2);
  assert.equal(p.events().length, 1);
  await p.write(clear + answer + 'Completed in 3s');
  assert.equal(p.starts().length, 2);
  assert.equal(p.events()[1].op, 'task-done');
});

test('回车之前排队的旧输出不能占用新轮次，粘贴换行不提交', async t => {
  const p = page(t);
  const queued = p.write('Completed in 9s');
  p.input('\x1b[200~问题\r正文\x1b[201~');
  assert.equal(p.starts().length, 0);
  p.input('\r');
  await queued;
  await p.write('\r\n' + ask);
  assert.equal(p.events().length, 1);
  assert.equal(p.events()[0].op, 'needs-action');
});

test('重绘短暂清屏时的 Other 回车不能当成普通授权确认', async t => {
  const p = page(t);
  p.input('开始'); p.input('\r');
  await p.write(ask);
  await p.write(clear);
  p.input('\r');
  await p.write(answer.replace('问题一', '旧题') + edit);
  assert.equal(p.events().length, 1);
  assert.equal(p.starts().length, 1);
});

test('同一批输出先重画旧完成行再显示新回答及下一题', async t => {
  const p = page(t);
  p.input('开始'); p.input('\r');
  await p.write(ask);
  p.input('\r');
  await p.write(clear + 'Completed in 2s\r\n' + answer + ask);
  assert.deepEqual(p.events().map(m => m.op), ['needs-action', 'needs-action']);
});

// 即使面板长得像 mcode，其他智能体按回车确认后也无需输出 Answers sent。
for (const program of ['claude', '/opt/bin/codex', 'codebuddy.cmd', 'mcode-helper', '/opt/mcode/custom']) {
  test(program + ' 无 Other 和回执时可连续确认、回答和完成', async t => {
    const p = page(t, '─ Ask ─', program);
    const choices = header + '│ 继续执行？\r\n│ › 是\r\n│   否\r\n';
    p.input('开始'); p.input('\r');
    await p.write(clear + choices);
    p.input('\x1b[B'); await p.write(clear + choices);
    assert.equal(p.starts().length, 1);
    assert.equal(p.events().length, 1);
    p.input('\r');
    assert.equal(p.starts().at(-1).reason, 'confirm');
    await p.write(clear + header + '│ Type your answer\r\n');
    p.input('继续');
    assert.equal(p.starts().length, 2);
    p.input('\r');
    await p.write(clear + 'Completed in 2s');
    assert.deepEqual(p.events().map(m => m.op), ['needs-action', 'needs-action', 'task-done']);
    assert.equal(new Set(p.events().map(m => m.turn)).size, 3);
  });
}

for (const program of ['/opt/bin/mcode', 'C:\\Tools\\MCode.cmd', 'mcode.exe']) {
  test(program + ' 按启动命令识别 mcode，进入编辑时不再通知', async t => {
    const p = page(t, '─ Ask ─', program);
    p.input('开始'); p.input('\r');
    await p.write(clear + ask);
    p.input('\r'); await p.write(clear + edit);
    assert.equal(p.starts().length, 1);
    assert.equal(p.events().length, 1);
  });
}

test('确认提示支持回车提交，重绘和光标应答不触发新轮次', async t => {
  const p = page(t, '授权\nApprove now');
  p.receive({ op: 'notify-pattern', pattern: 'Approve now\nFinished' });
  p.input('开始'); p.input('\r');
  await p.write('APPROVE NOW');
  assert.equal(p.events()[0].op, 'needs-action');
  p.input('\x1b[B'); await p.write(clear + 'Approve now\x1b[6n');
  assert.equal(p.events().length, 1);
  p.input('\r'); await p.write(clear + 'finished');
  assert.equal(p.events()[1].op, 'task-done');
});

