'use strict'
const el = id => document.getElementById(id)
let token = '', operator = false, people = [], timer
const usd = x => '$' + Number(x).toLocaleString('en-US', {minimumFractionDigits:2,maximumFractionDigits:6})
const count = x => Number(x).toLocaleString()
function notice(text, error = false) {
  clearTimeout(timer)
  el('notice').hidden = !text
  el('notice').className = error ? 'error' : ''
  el('notice').textContent = text
  timer = setTimeout(() => el('notice').hidden = true, 5500)
}
async function api(path, body, method = body ? 'POST' : 'GET') {
  const headers = {'Content-Type':'application/json'}
  if (token) headers.Authorization = 'Bearer ' + token
  const response = await fetch('/api/v1/' + path, {headers, method, body: JSON.stringify(body), redirect:'error'})
  const data = await response.json().catch(() => ({}))
  if (!response.ok) throw Error(data.message || '请求失败，请检查输入和权限。')
  return data.data
}
async function run(fn, btn) {
  if (btn) btn.disabled = true
  try { await fn() } catch (err) { notice(err.message, true) }
  finally { if (btn) btn.disabled = false }
}
function form(id, fn) {
  el(id).onsubmit = event => {
    event.preventDefault()
    const data = Object.fromEntries(new FormData(event.target))
    run(() => fn(data), event.submitter)
  }
}
function switchLogin(admin) {
  operator = admin
  el('mail').hidden = admin
  el('login').elements.email.disabled = admin
  el('label').textContent = admin ? '管理令牌' : '密码'
  el('member').classList.toggle('on', !admin)
  el('operator').classList.toggle('on', admin)
  el('login').reset()
}
el('member').onclick = () => switchLogin(false)
el('operator').onclick = () => switchLogin(true)
form('login', async data => {
  token = ''
  token = operator ? data.password.trim() : (await api('auth/login', data)).access_token
  el('login').reset()
  try { await load() } catch (e) { token = ''; throw e }
  el('welcome').hidden = true
  el('dashboard').hidden = el('logout').hidden = false
  notice('')
})
el('logout').onclick = async () => {
  try { await api('auth/logout', {}) } finally { token = ''; location.reload() }
}
function button(text, fn) {
  const node = document.createElement('button')
  node.textContent = text
  node.onclick = () => run(fn, node)
  return node
}
function table(id, headers, rows) {
  const t = document.createElement('table')
  const head = t.createTHead().insertRow()
  for (const text of headers) {
    const th = document.createElement('th')
    th.textContent = text
    head.append(th)
  }
  const body = t.createTBody()
  for (const row of rows) {
    const tr = body.insertRow()
    for (const cell of row) tr.insertCell().append(...(Array.isArray(cell) ? cell : [cell]))
  }
  if (!rows.length) {
    const td = body.insertRow().insertCell()
    td.colSpan = headers.length
    td.textContent = '暂无记录'
  }
  el(id).replaceChildren(t)
}
async function load() {
  const [me, groups, stats, keys, usage, plans] = await Promise.all(
    ['auth/me','groups/available','usage/stats','keys?page_size=100','usage?page_size=100','subscriptions'].map(path => api(path)))
  el('identity').textContent = me.email
  el('today').textContent = count(stats.today_requests)
  el('tokens').textContent = count(stats.total_tokens)
  el('cost').textContent = usd(stats.total_actual_cost)
  el('balance').textContent = me.role === 'admin' ? '不限' : usd(me.balance)
  document.querySelectorAll('.admin').forEach(n => n.hidden = me.role !== 'admin')
  document.querySelectorAll('[name=group_id]').forEach(s => s.replaceChildren(...groups.map(g => new Option(g.name, g.id))))
  const group = id => groups.find(g => g.id === id)?.name || id
  table('key-list', ['名称','密钥','分组','已用 / 额度','状态','操作'], keys.items.map(k => [
    k.name, k.key, group(k.group_id), usd(k.quota_used) + ' / ' + (k.quota ? usd(k.quota) : '不限'),
    k.status === 'active' ? '已启用' : '已停用',
    [button(k.status === 'active' ? '停用' : '启用', async () => {
      await api('keys/' + k.id, {status:k.status === 'active' ? 'inactive' : 'active'}, 'PUT')
      await load()
    }), button('删除', async () => {
      if (!confirm('永久删除密钥「' + k.name + '」？')) return
      await api('keys/' + k.id, undefined, 'DELETE')
      el('hide').click()
      await load()
    })]
  ]))
  table('history', ['请求时间','密钥 ID','模型','状态','输入 / 输出','费用'], usage.items.map(r => [
    new Date(r.created_at).toLocaleString(),r.api_key_id,r.model,r.status || '进行中',r.input_tokens+' / '+r.output_tokens,
    r.status === 102 || !r.status ? '预留 '+usd(r.actual_cost) : usd(r.actual_cost)]))
  table('subscriptions', ['分组','状态','到期时间','今日已用','每日限额'],plans.map(p => [
    group(p.group_id), p.status === 'active' ? '有效' : '到期', new Date(p.expires_at).toLocaleString(),
    usd(p.daily_usage), p.daily_limit ? usd(p.daily_limit) : '不限']))
  if (me.role !== 'admin') return
  const [accounts, users] = await Promise.all([api('admin/accounts?page_size=100'),api('admin/users?page_size=100')])
  people = users.items.filter(u => u.role !== 'admin')
  el('assign').elements.user_id.replaceChildren(...people.map(u => new Option(u.email, u.id)))
  table('pool', ['账号','平台','模型','并发','状态'],accounts.items.map(a => [
    a.name,a.platform,a.models.join(', '),a.in_flight+' / '+a.concurrency,a.status === 'active' ? '可用' : a.status === 'expired' ? '已过期' : '冷却中']))
  table('people', ['ID','邮箱','分组','余额','操作'], people.map(u => [
    u.id,u.email,group(u.group_id),usd(u.balance),button(u.status === 'active' ? '停用' : '启用', async () => {
      await api('admin/users/'+u.id,{status:u.status === 'active' ? 'disabled':'active'},'PUT')
      await load()
    })]))
}
el('refresh').onclick = () => run(load, el('refresh'))
document.querySelectorAll('[data-pane]').forEach(btn => btn.onclick = () => {
  document.querySelectorAll('.pane').forEach(p => p.hidden = p.id !== btn.dataset.pane)
  document.querySelectorAll('[data-pane]').forEach(n => n.classList.toggle('on', n === btn))
})
form('create',async d => {
  const key = await api('keys',{name:d.name,group_id:+d.group_id,quota:+d.quota,rpm:+d.rpm})
  el('create').reset()
  el('secret').textContent = key.key
  el('result').hidden = false
  await load()
})
el('hide').onclick = () => {el('secret').textContent = '';el('result').hidden = true}
el('copy').onclick = () => run(async () => {
  await navigator.clipboard.writeText(el('secret').textContent)
  notice('密钥已复制')
})
form('add',async d => {
  await api('admin/users',{...d,group_id:+d.group_id,balance:+d.balance})
  el('add').reset()
  await load()
  notice('用户已添加')
})
form('assign',async d => {
  const user = people.find(u => u.id === +d.user_id)
  if (!user || !confirm('为 ' + user.email + ' 设置订阅？已有订阅的期限和限额会被替换。')) return
  await api('admin/subscriptions/assign',{user_id:user.id,group_id:user.group_id,validity_days:+d.validity_days,daily_limit:+d.daily_limit})
  notice('订阅已设置')
})
form('generate',async d => {
  el('code').textContent = (await api('admin/redeem-codes/generate',{type:'balance',count:1,value:+d.value}))[0].code
})
form('redeem',async d => {
  await api('redeem',d)
  el('redeem').reset()
  await load()
  notice('兑换成功')
})
