// interconnect 架构测试台：用桩模块替代 @system.* 运行时接口，
// 加载 index.ux 的页面脚本，对手环端逻辑做全流程回归测试。
// 运行：node test/simulate.test.mjs
import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import path from 'node:path'

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..')
const ux = readFileSync(path.join(root, 'src/pages/index/index.ux'), 'utf8')
const script = ux.match(/<script>([\s\S]*?)<\/script>/)[1]
// 密钥不再内联；留空表示不校验，测试按空密钥运行
const SECRET = (ux.match(/secret:\s*'([^']*)'/) || [])[1] ?? ''

const CMD_TIMEOUT_MS = 8000
const RESULT_MS = 3000
const BUSY_MS = 1500
const UNLOCK_WINDOW_MS = 3000

// ---------------- 桩：interconnect 运行时 ----------------
const toasts = []
const sent = [] // 每次 conn.send 的 opts（data 为 JS 对象）

const conn = {
  onopen: null,
  onclose: null,
  onerror: null,
  onmessage: null,
  _rs: null,
  send (opts) { sent.push(opts); opts.success && opts.success({}) },
  getReadyState (opts) { this._rs = opts },
  diagnosis (opts) { opts.success && opts.success({ status: 0 }) },
  getApkStatus () { return 'CONNECTED' }
}
const interconnectStub = { instance () { return conn } }
const promptStub = {
  showToast (opts) { toasts.push(String(opts && opts.message)) }
}

const mods = {
  '@system.interconnect': interconnectStub,
  '@system.prompt': promptStub
}

// ---------------- 加载页面脚本 ----------------
const code = script
  .replace(/import\s+\{\s*([\w$]+)\s*\}\s*from\s*'([^']+)'/g,
    (m, n, mod) => `const ${n} = __mod(${JSON.stringify(mod)}).${n};`)
  .replace(/import\s+([\w$]+)\s+from\s*'([^']+)'/g,
    (m, v, mod) => `const ${v} = __mod(${JSON.stringify(mod)});`)
  .replace(/export\s+default\s*/, '__page = ')

const makePage = new Function('__mod', '__page', `${code}; return __page`)

let passed = 0
let failed = 0
function check (name, cond, detail) {
  if (cond) {
    passed++
    console.log(`PASS ${name}`)
  } else {
    failed++
    console.log(`FAIL ${name} ${detail === undefined ? '' : '-> ' + JSON.stringify(detail)}`)
  }
}
const tick = (ms = 10) => new Promise(r => setTimeout(r, ms))
// 页面按官方 demo 传 JS 对象（桥接层负责序列化）；这里兼容字符串与对象两种形态
const frames = () => sent.map(o => typeof o.data === 'string' ? JSON.parse(o.data) : o.data)
const resolveReady = (status) => conn._rs && conn._rs.success({ status })
const result = (f) => conn.onmessage({ data: JSON.stringify(f) })

async function main () {
  // Vela 框架：private 字段混入组件实例
  const page = makePage((m) => mods[m], {})
  Object.assign(page, page.private)

  // 1. onReady：创建 interconnect 单例、挂回调、启动轮询
  page.onReady()
  check('已挂接 interconnect 回调',
    !!conn.onmessage && !!conn.onerror && !!conn.onopen && !!conn.onclose)
  check('启动状态轮询定时器', page.statusTimer !== 0)
  check('初始未连接', page.linked === false)
  check('初始状态文案', page.status.includes('连接'), page.status)

  // 1b. 隐形锁：启动即锁定并开启 3 秒判定窗
  check('启动后处于锁定态', page._locked === true, page._locked)
  check('启动后解锁窗口开启', page._unlockWindow === true, page._unlockWindow)
  sent.length = 0
  page.onVolUp()
  check('锁定态不发送命令', frames().filter(f => f.type === 'key').length === 0)
  check('锁定态伪装已发送', page.resultText === '已发送', page.resultText)
  page.onSwipe({ direction: 'left' })
  check('判定窗内右→左滑解锁', page._locked === false && page._unlockWindow === false)
  await tick(UNLOCK_WINDOW_MS + 100)
  check('解锁后不会因窗口过期回锁', page._locked === false, page._locked)

  // 2. 轮询返回已连接：linked 翻绿并补发 hello
  sent.length = 0
  resolveReady(1)
  check('readyState=1 时 linked=true', page.linked === true, page.linked)
  check('状态显示已连接', page.status.includes('已连接'), page.status)
  const hello = frames().find(f => f.type === 'hello')
  check('连接后上报 hello', !!hello)
  check('hello 携带内联密钥', hello && hello.secret === SECRET, hello)

  // 3. 音量+：发送 key 帧，收到成功结果后显示结果
  sent.length = 0
  page.onVolUp()
  const cmd1 = frames().find(f => f.type === 'key')
  check('发送 vol_up 帧', cmd1 && cmd1.key === 'vol_up' && !!cmd1.id, cmd1)
  check('key 帧携带密钥', cmd1 && cmd1.secret === SECRET, cmd1)
  result({ type: 'result', id: cmd1.id, ok: true, message: '音量 50%' })
  await tick()
  check('成功结果写入提示', page.resultText === '音量 50%', page.resultText)
  check('成功结果样式为 ok', page.resultClass === 'ok', page.resultClass)
  await tick(RESULT_MS + 150)
  check('结果提示自动清除', page.resultText === '', page.resultText)

  // 4. 忙锁：BUSY_MS 内的第二次按键被忽略
  sent.length = 0
  page.onVolDown()
  page.onVolDown()
  check('忙锁内重复按键只发一帧', frames().filter(f => f.type === 'key').length === 1)
  result({ type: 'result', id: frames()[0].id, ok: true, message: '音量 42%' })
  await tick(BUSY_MS + 20)

  // 5. PC 返回失败：toast 展示原因
  toasts.length = 0
  page.onMute()
  const cmd2 = frames().filter(f => f.type === 'key').pop()
  result({ type: 'result', id: cmd2.id, ok: false, message: '密钥错误' })
  await tick()
  check('失败结果 toast 展示原因', toasts.includes('密钥错误'), toasts)
  await tick(BUSY_MS + 20)

  // 6. 轮询返回已断开：linked 必须向下同步
  resolveReady(2)
  check('readyState=2 时 linked=false', page.linked === false, page.linked)
  check('断开后状态文案', page.status.includes('未连接'), page.status)

  // 7. 未连接时不发送并提示
  sent.length = 0
  toasts.length = 0
  page.onAltTab()
  check('未连接不发送帧', sent.length === 0)
  check('未连接给出提示', toasts.some(t => t.includes('未连接')), toasts)

  // 8. 重新连上后可继续发送
  sent.length = 0
  resolveReady(1)
  check('重新连接后 linked=true', page.linked === true)
  await tick(BUSY_MS + 20)
  page.onAltTab()
  check('重连后命令可发送', frames().some(f => f.key === 'alt_tab'))
  const cmdCi = frames().filter(f => f.type === 'key').pop()
  result({ type: 'result', id: cmdCi.id, ok: true, message: '已切换到下一个窗口' })
  await tick(BUSY_MS + 20)

  // 9. 关机二次确认
  sent.length = 0
  page.onShutdown()
  check('首次关机进入确认态', page.pendingCmd === 'shutdown', page.pendingCmd)
  check('首次关机不发送', frames().filter(f => f.type === 'key').length === 0)
  check('确认态显示倒计时提示', page.resultText.includes('秒内再点确认'), page.resultText)
  check('确认按钮文案', page.shutdownLabel === '确认', page.shutdownLabel)
  page.onShutdown()
  const cmdS = frames().filter(f => f.type === 'key').pop()
  check('确认后发送 shutdown', cmdS && cmdS.key === 'shutdown', cmdS)
  check('确认态复位', page.pendingCmd === '', page.pendingCmd)
  check('确认后按钮文案复位', page.shutdownLabel === '关机', page.shutdownLabel)
  check('确认后倒计时提示清除', page.resultText === '', page.resultText)
  result({ type: 'result', id: cmdS.id, ok: true, message: '30秒后关机' })
  await tick(BUSY_MS + 20)

  // 10. 重启二次确认
  sent.length = 0
  page.onRestart()
  check('首次重启进入确认态', page.pendingCmd === 'restart', page.pendingCmd)
  page.onRestart()
  const cmdR = frames().filter(f => f.type === 'key').pop()
  check('确认后发送 restart', cmdR && cmdR.key === 'restart', cmdR)
  result({ type: 'result', id: cmdR.id, ok: true, message: '30秒后重启' })
  await tick(BUSY_MS + 20)

  // 11. 直按命令映射完整
  sent.length = 0
  const direct = [
    ['onVolUp', 'vol_up'],
    ['onVolDown', 'vol_down'],
    ['onMute', 'mute'],
    ['onAltTab', 'alt_tab'],
    ['onAltF4', 'alt_f4'],
    ['onSleep', 'sleep'],
    ['onAbort', 'abort']
  ]
  for (const [fn, key] of direct) {
    page[fn]()
    await tick(BUSY_MS + 20)
  }
  const cmds = frames().filter(f => f.type === 'key')
  check('7 个直按命令映射完整',
    JSON.stringify(cmds.map(c => c.key)) === JSON.stringify(direct.map(d => d[1])),
    cmds.map(c => c.key))
  for (const c of cmds) result({ type: 'result', id: c.id, ok: true, message: '' })
  await tick()

  // 12. 二级菜单导航：主界面 <-> 音量/电源/运行，诊断返回
  check('默认在主界面', page.view === 'main', page.view)
  page.onOpenVol()
  check('打开音量菜单', page.view === 'vol', page.view)
  page.onNav()
  check('从音量返回主界面', page.view === 'main', page.view)
  page.onOpenPower()
  check('打开电源菜单', page.view === 'power', page.view)
  page.onNav()
  page.onOpenRun()
  check('打开运行菜单', page.view === 'run', page.view)
  page.onNav()
  page.onToggleDiag()
  check('诊断页可打开', page.diagOpen === true)
  page.onNav()
  check('返回键关闭诊断页', page.diagOpen === false && page.view === 'main')

  // 12b. 二级菜单内右滑：返回主界面；左滑不处理
  page.onOpenRun()
  page.onSwipe({ direction: 'left' })
  check('左滑不返回', page.view === 'run', page.view)
  page.onSwipe({ direction: 'right' })
  check('右滑返回主界面', page.view === 'main', page.view)
  page.onToggleDiag()
  page.onSwipe({ direction: 'right' })
  check('诊断页右滑关闭诊断', page.diagOpen === false && page.view === 'main')
  let exited = false
  page.$app = { exit () { exited = true } }
  page.onSwipe({ direction: 'right' })
  check('主界面右滑退出应用', exited === true && page.view === 'main')

  // 13. 电脑端下发 menu 帧：条目数量与名称以电脑端为准
  conn.onmessage({
    data: JSON.stringify({
      type: 'menu',
      items: [
        { id: '0', name: '打开浏览器' },
        { id: '1', name: '' },
        { id: '', name: '无 ID 应忽略' }
      ]
    })
  })
  check('菜单条目写入 runItems', page.runItems.length === 2, page.runItems)
  check('菜单名称回退为 id', page.runItems[1].name === '1', page.runItems[1])
  sent.length = 0
  page.onRunTap(page.runItems[0])
  const cmdN = frames().filter(f => f.type === 'key').pop()
  check('运行项发送 run:<id>', cmdN && cmdN.key === 'run:0', cmdN)
  if (cmdN) result({ type: 'result', id: cmdN.id, ok: true, message: '已运行：打开浏览器' })
  await tick(BUSY_MS + 20)

  // 14. 空菜单：清空列表，无 id 的条目给提示
  conn.onmessage({ data: JSON.stringify({ type: 'menu', items: [] }) })
  check('空菜单清空列表', page.runItems.length === 0, page.runItems)
  toasts.length = 0
  page.onRunTap({ id: '' })
  check('无 id 运行项给出提示', toasts.some(t => t.includes('运行命令')), toasts)

  // 12. send 失败：提示发送失败
  const normalSend = conn.send
  conn.send = (opts) => { sent.push(opts); opts.fail && opts.fail({ code: 1, data: 'invalid data' }) }
  page.onMute()
  check('发送失败提示', page.resultText.includes('发送失败'), page.resultText)
  conn.send = normalSend
  await tick(BUSY_MS + 20)

  // 13. 命令超时：8 秒无响应
  toasts.length = 0
  page.onSleep()
  await tick(CMD_TIMEOUT_MS + 150)
  check('超时提示检查电脑端', page.resultText.includes('电脑无响应'), page.resultText)
  await tick(RESULT_MS + 150)

  // 14. 诊断页切换
  page.onToggleDiag()
  check('打开诊断页', page.diagOpen === true)
  page.onToggleDiag()
  check('关闭诊断页', page.diagOpen === false)

  // 15. 手动重连：回调保持可用、状态回到握手中
  page.onReconnect()
  check('重连后回调仍有效', !!conn.onmessage && !!conn.onopen)
  check('重连后状态文案', page.status.includes('连接中'), page.status)
  check('重连后轮询仍在运行', page.statusTimer !== 0)

  // 16. onDestroy：清理定时器不抛异常
  let crashed = false
  try { page.onDestroy() } catch (e) { crashed = true }
  check('onDestroy 无异常且停轮询', !crashed && page.statusTimer === 0)

  // 17. 判定窗过期：保持隐形锁定，且左滑不再解锁
  const page2 = makePage((m) => mods[m], {})
  Object.assign(page2, page2.private)
  page2.onReady()
  await tick(UNLOCK_WINDOW_MS + 100)
  check('窗口过期后仍锁定', page2._locked === true, page2._locked)
  check('窗口过期后判定窗关闭', page2._unlockWindow === false, page2._unlockWindow)
  page2.onSwipe({ direction: 'left' })
  check('窗口过期后左滑不解锁', page2._locked === true, page2._locked)
  page2.onDestroy()

  // 18. 退出重进：重新获得 3 秒判定窗
  const page3 = makePage((m) => mods[m], {})
  Object.assign(page3, page3.private)
  page3.onReady()
  check('重进后重新开启判定窗', page3._unlockWindow === true && page3._locked === true)
  page3.onSwipe({ direction: 'left' })
  check('重进后左滑可解锁', page3._locked === false)
  page3.onDestroy()

  console.log(`\n结果: ${passed} 通过, ${failed} 失败`)
  process.exit(failed ? 1 : 0)
}

main().catch(e => { console.error('测试台异常:', e); process.exit(1) })
