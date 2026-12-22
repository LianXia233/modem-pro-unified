'use strict';
'require view';
'require ui';
'require modemd.api as api';
'require modemd.store as store';
'require modemd.task as task';
'require modemd.fmt as fmt';
'require modemd.icons as icons';

/* 短信与企业微信推送管理视图（白色毛玻璃架构）
 *
 * 全面按内置 WebUI 对齐：
 *   - 短信列表（存储用量、切存储区 SM/ME/MT、长短信合流、搜索过滤、单删、全清）
 *   - 发送短信（实时字数计算、UCS2/GSM7 编码检测、分段预估、异步任务分段发送）
 *   - 企业微信机器人推送（免外部库离线 SVG 二维码、扫码轮询、登录凭据写入、
 *     模板变量定制、发送测试消息、登出）
 */

/* 存储区代号 → 中文名（后端 SmsStorage 返回的是 SM / ME / MT 原文）
   空值：FM350 一类固件的 AT+CPMS? 只回六个数字、不带区名，此时如实说「未报区名」，
   不能猜成 SM —— 猜错会让用户以为短信存在另一个区里。 */
function memLabel(m) {
	if (m === 'SM') return 'SIM 卡 (SM)';
	if (m === 'ME') return '模组内置 (ME)';
	if (m === 'MT') return '混合存储 (MT)';
	return m || '未报区名';
}

/* 短信锁 token：只放 sessionStorage，关闭标签页即失效；所有短信读写/删除/发送
   请求都通过 withSmsToken() 自动携带，页面不再出现「明明解锁了还报加锁」的半成品状态。 */
var SMS_TOKEN_KEY = 'modemd.smsToken';

function getSmsToken() {
	try { return window.sessionStorage.getItem(SMS_TOKEN_KEY) || ''; }
	catch (e) { return ''; }
}

function setSmsToken(tok) {
	try {
		if (tok) window.sessionStorage.setItem(SMS_TOKEN_KEY, tok);
		else window.sessionStorage.removeItem(SMS_TOKEN_KEY);
	}
	catch (e) { /* 隐私模式下不可写：退化为仅当前页面内存态 */ }
}

function withSmsToken(obj) {
	var out = Object.assign({}, obj || {});
	var tok = getSmsToken();
	if (tok) out.sms_token = tok;
	return out;
}

return view.extend({
	load: function () {
		fmt.ensureCss();
		store.start(api);
		var id = store.id() != null ? store.id() : undefined;
		var authReq = api.get('/api/sms/auth_status', withSmsToken({ modem_id: id }))
			.catch(function () { return { required: false, unlocked: true }; });
		return Promise.all([
			authReq,
			api.get('/api/sms/storage', { modem_id: id }).catch(function () { return {}; }),
			api.get('/api/wechat').catch(function () { return {}; }),
			api.get('/api/forward').catch(function () { return {}; }),
			api.get('/api/qq').catch(function () { return {}; })
		]).then(function (r) {
			var auth = r[0] || {};
			var locked = !!(auth.required && !auth.unlocked);
			if (locked) setSmsToken('');
			var smsReq = locked
				? Promise.resolve([])
				: api.get('/api/sms/read', withSmsToken({ modem_id: id })).catch(function (e) {
					if (e && /加锁/.test(e.message || '')) {
						locked = true;
						setSmsToken('');
					}
					return [];
				});
			var smscReq = locked
				? Promise.resolve(null)
				: api.get('/api/sms/smsc', withSmsToken({ modem_id: id })).catch(function () { return null; });
			return Promise.all([smsReq, smscReq]).then(function (sr) {
				return [sr[0], r[1] || {}, r[2] || {}, {
					required: !!auth.required,
					locked: locked || !!(auth.required && !getSmsToken())
				}, r[3] || {}, sr[1] || null, r[4] || {}];
			});
		});
	},

	render: function (data) {
		var self = this;
		var list = Array.isArray(data[0]) ? data[0] : [];
		var storage = data[1] || {};
		var wechat = (data[2] && data[2].data) ? data[2].data : (data[2] || {});
		var auth = data[3] || { required: false, locked: false };
		var locked = !!auth.locked;
		var forward = (data[4] && data[4].data) ? data[4].data : (data[4] || {});
		var smsc = data[5] || null;
		var qq = (data[6] && data[6].data) ? data[6].data : (data[6] || {});
		var id = store.id() != null ? store.id() : 0;

		/* 解锁短信（POST /api/sms/auth） */
		function unlockSms() {
			var inp = document.getElementById('sms-unlock-password');
			var pw = inp ? (inp.value || '') : '';
			if (!pw) {
				ui.addNotification(null, E('p', {}, '请输入短信密码'), 'warning');
				return;
			}
			api.post('/api/sms/auth', { modem_id: id, password: pw }).then(function (res) {
				if (res && res.token) setSmsToken(res.token);
				ui.addNotification(null, E('p', {}, '已解锁，正在加载短信'), 'info');
				window.location.reload();
			}).catch(function (e) {
				ui.addNotification(null, E('p', {}, '解锁失败: ' + (e.message || e)), 'error');
			});
		}

		/* 设置 / 修改 / 关闭短信密码（POST /api/sms/password） */
		function openPasswordModal() {
			var mask = E('div', { 'class': 'mp-modal-mask' }, [
				E('div', { 'class': 'mp-modal' }, [
					E('div', { 'class': 'mp-modal-hd' }, [
						E('h4', { 'class': 'mp-modal-title' }, auth.required ? '修改短信密码' : '设置短信密码'),
						E('button', {
							'class': 'mp-btn mp-btn-ghost mp-btn-sm',
							'click': function () { document.body.removeChild(mask); }
						}, '✕')
					]),
					E('div', { 'style': 'display:flex;flex-direction:column;gap:12px' }, [
						E('p', { 'style': 'font-size:12.5px;color:var(--mp-neutral-500);margin:0;line-height:1.5' },
							'启用后读取/删除/发送短信都需要先输入该密码；密码写入配置文件，重启后仍生效。'),
						E('input', {
							'id': 'modal-sms-password',
							'class': 'mp-input',
							'type': 'password',
							'placeholder': '输入新的短信密码（留空 = 关闭短信锁）'
						})
					]),
					E('div', { 'class': 'mp-modal-ft' }, [
						E('button', {
							'class': 'mp-btn mp-btn-ghost',
							'click': function () { document.body.removeChild(mask); }
						}, '取消'),
						E('button', {
							'class': 'mp-btn mp-btn-primary',
							'click': function (b) {
								var pw = (document.getElementById('modal-sms-password').value || '').trim();
								if (!pw && auth.required && !confirm('留空将关闭短信锁，确定吗？')) return;
								b.target.disabled = true;
								b.target.textContent = '保存中…';
								api.post('/api/sms/password', withSmsToken({ modem_id: id, password: pw })).then(function () {
									/* 改密码会让旧 token 失效；统一清掉本地 token 回到解锁页 */
									setSmsToken('');
									ui.addNotification(null, E('p', {}, pw ? '短信密码已保存' : '短信锁已关闭'), 'info');
									document.body.removeChild(mask);
									window.location.reload();
								}).catch(function (e) {
									ui.addNotification(null, E('p', {}, '保存失败: ' + (e.message || e)), 'error');
									b.target.disabled = false;
									b.target.textContent = '保存';
								});
							}
						}, '保存')
					])
				])
			]);
			document.body.appendChild(mask);
		}

		function lockNow() {
			api.post('/api/sms/lock', withSmsToken({ modem_id: id })).then(function () {
				setSmsToken('');
				ui.addNotification(null, E('p', {}, '短信已重新锁定'), 'info');
				window.location.reload();
			}).catch(function (e) {
				ui.addNotification(null, E('p', {}, '锁定失败: ' + (e.message || e)), 'error');
			});
		}

		var curTab = 'list';
		var pollTimer = null;

		/* 发送短信弹窗 */
		function openSendModal() {
			var mask = E('div', { 'class': 'mp-modal-mask' }, [
				E('div', { 'class': 'mp-modal' }, [
					E('div', { 'class': 'mp-modal-hd' }, [
						E('h4', { 'class': 'mp-modal-title' }, '发送短信'),
						E('button', {
							'class': 'mp-btn mp-btn-ghost mp-btn-sm',
							'click': function () { document.body.removeChild(mask); }
						}, '✕')
					]),
					E('div', { 'style': 'display:flex;flex-direction:column;gap:12px' }, [
						E('div', {}, [
							E('label', { 'style': 'display:block;font-size:12.5px;color:var(--mp-neutral-700);margin-bottom:4px;font-weight:500' }, '收件人号码:'),
							E('input', {
								'id': 'modal-sms-phone',
								'class': 'mp-input',
								'style': 'width:100%',
								'placeholder': '例如 +8613800138000'
							})
						]),
						E('div', {}, [
							E('label', { 'style': 'display:block;font-size:12.5px;color:var(--mp-neutral-700);margin-bottom:4px;font-weight:500' }, '短信正文:'),
							E('textarea', {
								'id': 'modal-sms-content',
								'class': 'mp-input',
								'style': 'width:100%;height:100px;resize:vertical',
								'placeholder': '输入短信正文…'
							})
						]),
						E('div', { 'id': 'modal-sms-counter', 'style': 'font-size:12px;color:var(--mp-neutral-500);display:flex;justify-content:space-between' }, [
							E('span', {}, '长度: 0 字'),
							E('span', {}, '编码: ASCII (单条限 160 字)')
						])
					]),
					E('div', { 'class': 'mp-modal-ft' }, [
						E('button', {
							'class': 'mp-btn mp-btn-ghost',
							'click': function () { document.body.removeChild(mask); }
						}, '取消'),
						E('button', {
							'id': 'modal-btn-send',
							'class': 'mp-btn mp-btn-primary',
							'click': function (b) {
								var to = (document.getElementById('modal-sms-phone').value || '').trim();
								var body = document.getElementById('modal-sms-content').value || '';
								if (!to || !body) { alert('请输入收件人号码与正文'); return; }

								b.target.disabled = true;
								b.target.textContent = '提交中…';
								task.run(api, 'sms.send', withSmsToken({ modem_id: id, phone: to, content: body }), { timeout: 90000 })
									.then(function () {
										ui.addNotification(null, E('p', {}, '短信已发送'), 'info');
										document.body.removeChild(mask);
										window.location.reload();
									})
									.catch(function (e) {
										alert('发送失败: ' + (e.message || e));
										b.target.disabled = false;
										b.target.textContent = '发送';
									});
							}
						}, '确认发送')
					])
				])
			]);

			var textarea = mask.querySelector('#modal-sms-content');
			var counter = mask.querySelector('#modal-sms-counter');
			textarea.addEventListener('input', function () {
				var val = textarea.value;
				var len = val.length;
				var hasNonAscii = /[^\x00-\x7F]/.test(val);
				// 单条 160/70；超过一条就按 UDH 扣除后的 153/67 重算
				var seg = Math.ceil(len / (hasNonAscii ? 70 : 160)) || 1;
				if (seg > 1) seg = Math.ceil(len / (hasNonAscii ? 67 : 153)) || 1;
				counter.children[0].textContent = '长度: ' + len + ' 字 (预计 ' + seg + ' 条)';
				counter.children[1].textContent = hasNonAscii
					? '编码: UCS2 UTF-16 (单条约 70 字，长短信每段 67 字)'
					: '编码: GSM7 (单条约 160 字，长短信每段 153 字)';
			});

			document.body.appendChild(mask);
		}

		/* 设置短信中心号码（POST /api/sms/smsc） */
		function openSmscModal() {
			var mask = E('div', { 'class': 'mp-modal-mask' }, [
				E('div', { 'class': 'mp-modal' }, [
					E('div', { 'class': 'mp-modal-hd' }, [
						E('h4', { 'class': 'mp-modal-title' }, '设置短信中心号码'),
						E('button', {
							'class': 'mp-btn mp-btn-ghost mp-btn-sm',
							'click': function () { document.body.removeChild(mask); }
						}, '×')
					]),
					E('div', { 'class': 'mp-modal-bd' }, [
						E('div', { 'class': 'mp-field' }, [
							E('label', { 'class': 'mp-label' }, '短信中心号码（SMSC）'),
							E('input', {
								'id': 'modal-smsc-number',
								'class': 'mp-input',
								'placeholder': '+8613800100500',
								'value': smsc ? (smsc.number || '') : ''
							})
						]),
						E('div', { 'class': 'mp-field' }, [
							E('label', { 'class': 'mp-label' }, '类型（TON/NPI，常用 145）'),
							E('select', { 'id': 'modal-smsc-type', 'class': 'mp-select' }, [
								E('option', { 'value': '145', 'selected': !smsc || smsc.smsc_type === 145 || !smsc.smsc_type ? 'selected' : null }, '145 · 国际号码'),
								E('option', { 'value': '129', 'selected': smsc && smsc.smsc_type === 129 ? 'selected' : null }, '129 · 国内号码'),
								E('option', { 'value': '161', 'selected': smsc && smsc.smsc_type === 161 ? 'selected' : null }, '161 · 国内未知')
							])
						]),
						E('p', { 'style': 'font-size:12px;color:var(--mp-neutral-500);margin:0;line-height:1.5' },
							'直接下发 AT+CSCA 到模组；号码错误会导致短信无法收发，请向运营商确认后再改。')
					]),
					E('div', { 'class': 'mp-modal-ft' }, [
						E('button', {
							'class': 'mp-btn mp-btn-ghost',
							'click': function () { document.body.removeChild(mask); }
						}, '取消'),
						E('button', {
							'class': 'mp-btn mp-btn-primary',
							'click': ui.createHandlerFn(self, function (btn) {
								var num = (document.getElementById('modal-smsc-number').value || '').trim();
								var typ = parseInt(document.getElementById('modal-smsc-type').value, 10) || 145;
								if (!num) { alert('请输入短信中心号码'); return; }
								btn.disabled = true;
								api.post('/api/sms/smsc', withSmsToken({ modem_id: id, number: num, smsc_type: typ })).then(function () {
									ui.addNotification(null, E('p', {}, '短信中心已更新'), 'info');
									document.body.removeChild(mask);
									window.location.reload();
								}).catch(function (e) {
									ui.addNotification(null, E('p', {}, '设置失败: ' + (e.message || e)), 'error');
									btn.disabled = false;
								});
							})
						}, '保存')
					])
				])
			]);
			document.body.appendChild(mask);
		}

		/* 根容器 */
		var root = E('div', { 'class': 'mp-wrap' }, [
			fmt.renderTabBar('sms'),

			/* 1. Header */
			E('div', { 'class': 'mp-header' }, [
				E('div', { 'style': 'display:flex;align-items:center;gap:12px;flex-wrap:wrap' }, [
					E('div', { 'class': 'mp-title-badge' }, icons.get('sms', 18)),
					E('div', {}, [
						E('h2', { 'class': 'mp-title-text' }, '5G 终端 · ' + fmt.T('SMS')),
						E('div', { 'class': 'mp-subtitle-text' },
							'模组短信接收 / 发送 / 发件归档 · 企业微信 / Webhook / QQ 机器人推送')
					])
				]),
				E('div', { 'style': 'display:flex;align-items:center;gap:8px;flex-wrap:wrap' }, [
					locked ? '' : E('button', {
						'class': 'mp-btn mp-btn-primary mp-btn-sm',
						'click': function () { openSendModal(); }
					}, [ icons.get('sms', 13), ' 发送短信' ]),
					E('button', {
						'class': 'mp-btn mp-btn-ghost mp-btn-sm',
						'click': ui.createHandlerFn(self, function () { window.location.reload(); })
					}, [ icons.get('refresh', 13), ' 刷新' ])
				])
			]),

			/* 2. 子页签导航 */
			E('div', { 'class': 'mp-subtabs' }, [
				E('button', { 'class': 'mp-subtab-btn active', 'data-tab': 'list', 'click': function (e) { self.switchTab('list', e.target); } }, [
					icons.get('sms', 15), ' 短信收件箱'
				]),
				E('button', { 'class': 'mp-subtab-btn', 'data-tab': 'wechat', 'click': function (e) { self.switchTab('wechat', e.target); } }, [
					icons.get('wechat', 15), ' 微信机器人推送'
				]),
				E('button', { 'class': 'mp-subtab-btn', 'data-tab': 'forward', 'click': function (e) { self.switchTab('forward', e.target); } }, [
					icons.get('dial', 15), ' Webhook 转发'
				]),
				E('button', { 'class': 'mp-subtab-btn', 'data-tab': 'qq', 'click': function (e) { self.switchTab('qq', e.target); } }, [
					icons.get('wechat', 15), ' QQ 机器人推送'
				])
			]),

			/* 3. 子页面 1：短信收件箱（含可选短信锁） */
			E('div', { 'id': 'sub-sms-list', 'class': 'mp-subpane' }, [
				/* 短信锁状态与操作卡片 */
				E('div', { 'class': 'mp-card', 'style': 'padding:14px 20px' }, [
					E('div', { 'style': 'display:flex;align-items:center;justify-content:space-between;flex-wrap:wrap;gap:12px' }, [
						E('div', { 'style': 'display:flex;align-items:center;gap:10px;font-size:13px;flex-wrap:wrap' }, [
							E('span', { 'style': 'font-weight:600' }, '短信访问锁:'),
							E('span', { 'class': 'mp-badge ' + (!auth.required ? 'mp-badge-muted' : (locked ? 'mp-badge-warning' : 'mp-badge-success')) },
								!auth.required ? '未启用' : (locked ? '已锁定' : '已解锁'))
						]),
						E('div', { 'style': 'display:flex;align-items:center;gap:8px;flex-wrap:wrap' }, [
							auth.required && !locked ? E('button', {
								'class': 'mp-btn mp-btn-ghost mp-btn-sm',
								'click': function () { lockNow(); }
							}, '锁定短信') : '',
							auth.required && !locked ? E('button', {
								'class': 'mp-btn mp-btn-ghost mp-btn-sm',
								'click': function () { openPasswordModal(); }
							}, '修改密码') : '',
							!auth.required ? E('button', {
								'class': 'mp-btn mp-btn-ghost mp-btn-sm',
								'click': function () { openPasswordModal(); }
							}, '设置短信密码') : ''
						])
					])
				])
			].concat(locked ? [E('div', { 'class': 'mp-card' }, [
					E('div', { 'class': 'mp-card-hd' }, [
						E('h3', { 'class': 'mp-card-title' }, [
							E('span', { 'innerHTML': icons.sms(17) }),
							'短信已加锁'
						]),
						E('span', { 'class': 'mp-badge mp-badge-warning' }, '需要短信密码')
					]),
					E('div', { 'style': 'display:flex;flex-direction:column;gap:12px;max-width:420px;padding:8px 0' }, [
						E('p', { 'style': 'font-size:13px;color:var(--mp-neutral-500);margin:0;line-height:1.6' },
							'读取、删除、发送短信前需要输入短信密码。解锁凭据仅保存在当前标签页，1 小时后自动失效。'),
						E('input', {
							'id': 'sms-unlock-password',
							'class': 'mp-input',
							'type': 'password',
							'placeholder': '请输入短信密码'
						}),
						E('div', {}, [
							E('button', {
								'class': 'mp-btn mp-btn-primary',
								'click': function () { unlockSms(); }
							}, '解锁短信')
						])
					])
				])] : [
				/* 存储区状态卡片 */
				E('div', { 'class': 'mp-card', 'style': 'padding:14px 20px' }, [
					E('div', { 'style': 'display:flex;align-items:center;justify-content:space-between;flex-wrap:wrap;gap:12px' }, [
						E('div', { 'style': 'display:flex;align-items:center;gap:12px;font-size:13px' }, [
							E('span', { 'style': 'font-weight:600' }, '短信存储区:'),
							/* 后端 SmsStorage 的字段是 current（= mem1）与 mem1_used / mem1_total，
							   没有 cur / counts —— 之前读错导致徽章永远显示默认 SM、容量不显示 */
							E('span', { 'class': 'mp-badge mp-badge-primary' }, memLabel(storage.current || storage.mem1)),
							(storage.mem1_total > 0)
								? E('span', { 'style': 'color:var(--mp-neutral-500)' }, '容量: ' + storage.mem1_used + ' / ' + storage.mem1_total)
								: ''
						]),
						E('div', { 'style': 'display:flex;align-items:center;gap:8px;flex-wrap:wrap' }, [
							E('span', { 'style': 'font-size:12px;color:var(--mp-neutral-500)' },
								'短信中心: ' + (smsc && smsc.number ? (smsc.number + (smsc.smsc_type ? ' / ' + smsc.smsc_type : '')) : '未知')),
							E('button', {
								'class': 'mp-btn mp-btn-ghost mp-btn-sm',
								'click': function () { openSmscModal(); }
							}, '设置短信中心'),
							E('label', { 'style': 'font-size:12px;color:var(--mp-neutral-500)' }, '切换存储区:'),
							E('select', { 'id': 'sel-sms-mem', 'class': 'mp-select', 'style': 'min-width:120px' },
								(function () {
									var mems = (storage.supported && storage.supported.length)
										? storage.supported : ['SM', 'ME', 'MT'];
									var cur = storage.current || storage.mem1 || '';
									var opts = mems.map(function (m) {
										return E('option', { 'value': m, 'selected': (cur === m) ? 'selected' : null }, memLabel(m));
									});
									/* AT+CPMS? 只回六个数字（没有区名）时下拉框无从选中：
									   加一条禁用占位，既如实反映「不知道当前区」，也挡住把空值发进 AT+CPMS */
									if (!cur) {
										opts.unshift(E('option', { 'value': '', 'selected': 'selected', 'disabled': 'disabled' },
											'模组未上报区名'));
									}
									return opts;
								})()
							),
							E('button', {
								'class': 'mp-btn mp-btn-ghost mp-btn-sm',
								'click': ui.createHandlerFn(self, function (btn) {
									var mem = document.getElementById('sel-sms-mem').value;
									if (!mem) {
										ui.addNotification(null, E('p', {}, '模组没上报当前存储区名，无法切换；请先读一次短信或改用 AT+CPMS 手动指定'), 'warning');
										return;
									}
									btn.disabled = true;
									/* 切存储区要下发 AT+CPMS 再回读确认，同步 POST 会撞上代理 20s 超时 */
									task.run(api, 'sms.storage.set', withSmsToken({ modem_id: id, mem: mem })).then(function () {
										ui.addNotification(null, E('p', {}, '已切到存储区 ' + memLabel(mem)), 'info');
										window.location.reload();
									}).catch(function (e) {
										ui.addNotification(null, E('p', {}, '切换失败: ' + (e.message || e)), 'error');
										btn.disabled = false;
									});
								})
							}, '切换')
						])
					])
				]),

				/* 列表与搜索操作卡片 */
				E('div', { 'class': 'mp-card' }, [
					E('div', { 'class': 'mp-card-hd' }, [
						E('h3', { 'class': 'mp-card-title' }, [
							E('span', { 'innerHTML': icons.sms(17) }),
							'短信列表 (' + list.length + ' 条)'
						]),
						E('div', { 'class': 'mp-card-actions' }, [
							E('input', {
								'id': 'sms-search-input',
								'class': 'mp-input',
								'style': 'width:180px',
								'placeholder': '过滤号码或内容…'
							}),
							E('button', {
								'class': 'mp-btn mp-btn-danger mp-btn-sm',
								'click': ui.createHandlerFn(self, function () {
									if (!confirm('确定要清空模组里的所有短信和本地发件归档吗？此操作不可逆！')) return;
									return api.post('/api/sms/delete', withSmsToken({ modem_id: id, all: true })).then(function () {
										ui.addNotification(null, E('p', {}, '所有短信已删除'), 'info');
										window.location.reload();
									}).catch(function (e) {
										ui.addNotification(null, E('p', {}, '删除失败: ' + (e.message || e)), 'error');
									});
								})
							}, '全部清空')
						])
					]),
					E('div', { 'id': 'sms-table-wrap' }, [ self.renderSmsTable(list, id) ])
				])
				])
			),

			/* 4. 子页面 2：企业微信推送管理 */
			E('div', { 'id': 'sub-sms-wechat', 'class': 'mp-subpane', 'style': 'display:none' }, [
				E('div', { 'class': 'mp-card' }, [
					E('div', { 'class': 'mp-card-hd' }, [
						E('h3', { 'class': 'mp-card-title' }, [
							E('span', { 'innerHTML': icons.wechat(17) }),
							'企业微信机器人转发设置'
						]),
						E('span', { 'class': 'mp-badge ' + (wechat.logged_in ? 'mp-badge-success' : 'mp-badge-muted') },
							wechat.logged_in ? '已登录微信' : '未登录')
					]),

					/* 微信登录态与二维码展示区 */
					E('div', { 'style': 'margin-bottom:18px;padding-bottom:16px;border-bottom:1px solid var(--mp-border-glass-subtle)' }, [
						E('div', { 'style': 'display:flex;align-items:center;gap:18px;flex-wrap:wrap' }, [
							/* 二维码区域 */
							wechat.qr_png ? E('div', {
								'style': 'width:140px;height:140px;background:#fff;border-radius:12px;padding:8px;border:1px solid var(--mp-border-glass);display:flex;align-items:center;justify-content:center'
							}, [
								E('img', { 'src': wechat.qr_png, 'style': 'width:100%;height:100%;object-fit:contain' })
							]) : E('div', {
								'style': 'width:120px;height:120px;background:rgba(241,245,249,0.7);border-radius:12px;display:flex;align-items:center;justify-content:center;color:var(--mp-neutral-500);font-size:12px'
							}, '暂无二维码'),

							/* 扫码指引与操作 */
							E('div', { 'style': 'display:flex;flex-direction:column;gap:8px;max-width:440px' }, [
								E('div', { 'style': 'font-size:14px;font-weight:600;color:var(--mp-neutral-900)' },
									wechat.logged_in ? ('已成功登录企业微信 (Bot ID: ' + (wechat.bot_id || '-') + ')') : (wechat.qr_png ? '请使用企业微信 App 扫描二维码' : '点击下方按钮获取扫码登录二维码')),
								E('p', { 'style': 'font-size:12.5px;color:var(--mp-neutral-500);margin:0;line-height:1.5' },
									wechat.logged_in ? ('推送目标: ' + (wechat.to_user_id || wechat.effective_target || '未指定（将推送给最近发送者）')) : '二维码由设备后端原生离线生成，有效期内可直接扫码授权。'),
								E('div', { 'style': 'display:flex;gap:8px;margin-top:4px' }, [
									wechat.logged_in ? E('button', {
										'class': 'mp-btn mp-btn-danger mp-btn-sm',
										'click': ui.createHandlerFn(self, function (btn) {
											if (!confirm('确定要注销企业微信登录凭据吗？')) return;
											btn.disabled = true;
											api.post('/api/wechat/logout').then(function () {
												ui.addNotification(null, E('p', {}, '已注销微信登录'), 'info');
												window.location.reload();
											}).catch(function (e) {
												ui.addNotification(null, E('p', {}, '注销失败: ' + (e.message || e)), 'error');
												btn.disabled = false;
											});
										})
									}, '退出登录') : E('button', {
										'class': 'mp-btn mp-btn-primary mp-btn-sm',
										'click': ui.createHandlerFn(self, function (btn) {
											btn.disabled = true;
											btn.textContent = '获取中…';
											api.post('/api/wechat/login').then(function () {
												ui.addNotification(null, E('p', {}, '二维码已生成，请尽快扫码'), 'info');
												window.location.reload();
											}).catch(function (e) {
												ui.addNotification(null, E('p', {}, '获取失败: ' + (e.message || e)), 'error');
												btn.disabled = false;
											});
										})
									}, '获取登录二维码'),
									wechat.logged_in ? E('button', {
										'class': 'mp-btn mp-btn-ghost mp-btn-sm',
										'click': ui.createHandlerFn(self, function (btn) {
											btn.disabled = true;
											btn.textContent = '测试中…';
											api.post('/api/wechat/test').then(function () {
												ui.addNotification(null, E('p', {}, '测试通知已成功下发'), 'info');
											}).catch(function (e) {
												ui.addNotification(null, E('p', {}, '测试发送失败: ' + (e.message || e)), 'error');
											}).finally(function () { btn.disabled = false; btn.textContent = '发送测试消息'; });
										})
									}, '发送测试消息') : ''
								])
							])
						])
					]),

					/* 微信推送配置表单 */
					E('div', { 'style': 'max-width:600px;display:flex;flex-direction:column;gap:14px' }, [
						E('div', { 'style': 'display:flex;align-items:center;justify-content:space-between;padding:8px 0' }, [
							E('label', { 'style': 'font-size:13px;font-weight:600' }, '启用短信自动推送到微信:'),
							E('input', { 'id': 'wc-enabled', 'type': 'checkbox', 'checked': !!wechat.enabled })
						]),
						E('div', {}, [
							E('label', { 'style': 'display:block;font-size:12.5px;font-weight:600;margin-bottom:4px' }, '推送目标成员 User ID (可留空自动识别):'),
							E('input', {
								'id': 'wc-to-user',
								'class': 'mp-input',
								'style': 'width:100%',
								'value': wechat.to_user_id || '',
								'placeholder': '留空则自动推送给最近发送过消息给机器人的成员'
							})
						]),
						E('div', {}, [
							E('label', { 'style': 'display:block;font-size:12.5px;font-weight:600;margin-bottom:4px' }, '通知消息模板:'),
							E('textarea', {
								'id': 'wc-template',
								'class': 'mp-input',
								'style': 'width:100%;height:110px;resize:vertical',
								'placeholder': '例如：📩 新短信{parts}\n模组：{modem}\n号码：{number}\n时间：{time}\n内容：{content}'
							}, wechat.template || '')
						]),
						E('div', { 'style': 'display:flex;align-items:center;gap:6px;flex-wrap:wrap;font-size:12px;color:var(--mp-neutral-500)' }, [
							E('span', {}, '可用替换标签:'),
							E('span', { 'class': 'mp-badge mp-badge-muted', 'style': 'cursor:pointer', 'click': function () { self.insertTag('{modem}'); } }, '{modem}'),
							E('span', { 'class': 'mp-badge mp-badge-muted', 'style': 'cursor:pointer', 'click': function () { self.insertTag('{number}'); } }, '{number}'),
							E('span', { 'class': 'mp-badge mp-badge-muted', 'style': 'cursor:pointer', 'click': function () { self.insertTag('{time}'); } }, '{time}'),
							E('span', { 'class': 'mp-badge mp-badge-muted', 'style': 'cursor:pointer', 'click': function () { self.insertTag('{content}'); } }, '{content}'),
							E('span', { 'class': 'mp-badge mp-badge-muted', 'style': 'cursor:pointer', 'click': function () { self.insertTag('{parts}'); } }, '{parts}')
						]),
						E('div', { 'style': 'padding-top:6px' }, [
							E('button', {
								'class': 'mp-btn mp-btn-primary',
								'click': ui.createHandlerFn(self, function (btn) {
									var en = document.getElementById('wc-enabled').checked;
									var to = (document.getElementById('wc-to-user').value || '').trim();
									var tmpl = document.getElementById('wc-template').value;

									btn.disabled = true;
									btn.textContent = '保存中…';
									api.post('/api/wechat/set', {
										enabled: en,
										to_user_id: to,
										template: tmpl
									}).then(function () {
										ui.addNotification(null, E('p', {}, '微信推送设置已保存生效'), 'info');
										window.location.reload();
									}).catch(function (e) {
										ui.addNotification(null, E('p', {}, '保存失败: ' + (e.message || e)), 'error');
										btn.disabled = false;
										btn.textContent = '保存配置';
									});
								})
							}, '保存配置')
						])
					])
				])
			])
			,

			/* 5. 子页面 3：通用 Webhook 转发 */
			E('div', { 'id': 'sub-sms-forward', 'class': 'mp-subpane', 'style': 'display:none' }, [
				E('div', { 'class': 'mp-card' }, [
					E('div', { 'class': 'mp-card-hd' }, [
						E('h3', { 'class': 'mp-card-title' }, [
							E('span', { 'innerHTML': icons.get('dial', 17) }),
							'Webhook 转发设置'
						]),
						E('span', { 'class': 'mp-badge ' + (forward.enabled && forward.configured ? 'mp-badge-success' : 'mp-badge-muted') },
							!forward.configured ? '未配置地址' : (forward.enabled ? '已启用' : '已停用'))
					]),
					E('p', { 'style': 'font-size:12.5px;color:var(--mp-neutral-500);margin:0 0 14px;line-height:1.6' },
						'新短信到达时按 JSON 模板 POST 到任意 HTTP(S) 地址（飞书 / 钉钉 / Telegram / ServerChan / 自建 Webhook）。模板占位符：{modem} {number} {time} {content} {parts}，替换后必须是合法 JSON。'),
					E('div', { 'class': 'mp-field' }, [
						E('label', { 'class': 'mp-label' }, '运行开关'),
						E('select', { 'id': 'fwd-enabled', 'class': 'mp-select' }, [
							E('option', { 'value': '1', 'selected': forward.enabled ? 'selected' : null }, '启用'),
							E('option', { 'value': '0', 'selected': !forward.enabled ? 'selected' : null }, '停用')
						])
					]),
					E('div', { 'class': 'mp-field' }, [
						E('label', { 'class': 'mp-label' }, 'Webhook 地址'),
						E('input', {
							'id': 'fwd-url',
							'class': 'mp-input',
							'placeholder': forward.url ? ('已配置：' + forward.url + '（留空保持原地址）') : 'https://example.com/hook'
						})
					]),
					E('div', { 'class': 'mp-field' }, [
						E('label', { 'class': 'mp-label' }, 'JSON 请求体模板'),
						E('textarea', {
							'id': 'fwd-template',
							'class': 'mp-input',
							'style': 'width:100%;height:96px;resize:vertical;font-family:ui-monospace,monospace;font-size:12px'
						}, forward.template || forward.default_template || '')
					]),
					E('div', { 'class': 'mp-field' }, [
						E('label', { 'class': 'mp-label' }, '只转发这些发送者（逗号分隔子串，留空不限制）'),
						E('input', {
							'id': 'fwd-senders',
							'class': 'mp-input',
							'value': forward.allowed_senders || '',
							'placeholder': '例如 10086,95588'
						})
					]),
					E('div', { 'class': 'mp-field' }, [
						E('label', { 'class': 'mp-label' }, '定时状态巡检推送（分钟，0 = 关闭）'),
						E('input', { 'id': 'fwd-status-minutes', 'class': 'mp-input', 'type': 'number', 'min': '0', 'max': '1440', 'value': String(forward.status_push_minutes == null ? 0 : forward.status_push_minutes) })
					]),
					E('div', { 'style': 'display:flex;gap:8px;flex-wrap:wrap;margin-top:12px' }, [
						E('button', {
							'class': 'mp-btn mp-btn-primary mp-btn-sm',
							'click': ui.createHandlerFn(self, function (btn) {
								var payload = {
									enabled: document.getElementById('fwd-enabled').value === '1' ? '1' : '0',
									template: document.getElementById('fwd-template').value || '',
									allowed_senders: document.getElementById('fwd-senders').value || '',
									status_push_minutes: document.getElementById('fwd-status-minutes').value || '0'
								};
								var url = (document.getElementById('fwd-url').value || '').trim();
								if (url) payload.url = url;
								btn.disabled = true;
								api.post('/api/forward/set', payload).then(function () {
									ui.addNotification(null, E('p', {}, 'Webhook 配置已保存'), 'info');
									window.location.reload();
								}).catch(function (e) {
									ui.addNotification(null, E('p', {}, '保存失败: ' + (e.message || e)), 'error');
									btn.disabled = false;
								});
							})
						}, '保存 Webhook 配置'),
						E('button', {
							'class': 'mp-btn mp-btn-ghost mp-btn-sm',
							'click': ui.createHandlerFn(self, function (btn) {
								if (!forward.configured) {
									ui.addNotification(null, E('p', {}, '请先填写并保存 Webhook 地址'), 'warning');
									return;
								}
								btn.disabled = true;
								api.post('/api/forward/test', {}).then(function () {
									ui.addNotification(null, E('p', {}, '测试消息已发送'), 'info');
									btn.disabled = false;
								}).catch(function (e) {
									ui.addNotification(null, E('p', {}, '测试失败: ' + (e.message || e)), 'error');
									btn.disabled = false;
								});
							})
						}, '发送测试消息'),
						forward.configured ? E('button', {
							'class': 'mp-btn mp-btn-danger mp-btn-sm',
							'click': ui.createHandlerFn(self, function (btn) {
								if (!confirm('确定清除已配置的 Webhook 地址吗？')) return;
								btn.disabled = true;
								api.post('/api/forward/set', { enabled: '0', url: '' }).then(function () {
									ui.addNotification(null, E('p', {}, 'Webhook 地址已清除'), 'info');
									window.location.reload();
								}).catch(function (e) {
									ui.addNotification(null, E('p', {}, '清除失败: ' + (e.message || e)), 'error');
									btn.disabled = false;
								});
							})
						}, '清除地址') : ''
					]),
					E('div', { 'style': 'margin-top:14px;font-size:12px;color:var(--mp-neutral-500);line-height:1.6' }, [
						'累计成功 ' + (forward.sent_ok || 0) + ' 次 / 失败 ' + (forward.sent_fail || 0) + ' 次',
						forward.last_send ? (' · 最近一次：' + (forward.last_send.ok ? '成功' : ('失败（' + (forward.last_send.msg || '未知') + '）')) + ' @ ' + (forward.last_send.at || '')) : '',
						forward.transport_ok === false ? ' · ⚠ 系统缺少 curl，HTTPS 推送不可用' : ''
					])
				])
			])
			,

			/* 6. 子页面 4：QQ 机器人官方 API v2 推送 */
			E('div', { 'id': 'sub-sms-qq', 'class': 'mp-subpane', 'style': 'display:none' }, [
				E('div', { 'class': 'mp-card' }, [
					E('div', { 'class': 'mp-card-hd' }, [
						E('h3', { 'class': 'mp-card-title' }, [
							E('span', { 'innerHTML': icons.get('wechat', 17) }),
							'QQ 机器人推送设置'
						]),
						E('span', { 'class': 'mp-badge ' + (qq.gateway_status === 'online' ? 'mp-badge-success' : (qq.gateway_status === 'error' ? 'mp-badge-warning' : 'mp-badge-muted')) },
							qq.gateway_status === 'online' ? '网关在线' : (qq.gateway_status === 'connecting' ? '连接中' : (qq.gateway_status === 'error' ? '网关异常' : '未启用')))
					]),
					E('p', { 'style': 'font-size:12.5px;color:var(--mp-neutral-500);margin:0 0 14px;line-height:1.6' },
						'通过 QQ 官方机器人网关保持长连接，采用平台要求的「被动回复」模式（QQ 已停止 API v2 主动推送）：在 QQ 中给机器人发送消息后 5 分钟内可回复「状态 / 流量 / 短信 / 帮助」，无窗口时新短信会进入待发队列并在下次发消息时补发。支持 Markdown 自适应（失败回退纯文本，600 秒冷却）、内嵌「打开管理页」按钮与每分钟节流。'),
					E('div', { 'class': 'mp-field' }, [
						E('label', { 'class': 'mp-label' }, '运行开关'),
						E('select', { 'id': 'qq-enabled', 'class': 'mp-select' }, [
							E('option', { 'value': '1', 'selected': qq.enabled ? 'selected' : null }, '启用'),
							E('option', { 'value': '0', 'selected': !qq.enabled ? 'selected' : null }, '停用')
						])
					]),
					E('div', { 'class': 'mp-field' }, [
						E('label', { 'class': 'mp-label' }, 'AppID'),
						E('input', { 'id': 'qq-app-id', 'class': 'mp-input', 'value': qq.app_id || '', 'placeholder': 'QQ 开放平台机器人 AppID' })
					]),
					E('div', { 'class': 'mp-field' }, [
						E('label', { 'class': 'mp-label' }, 'AppSecret'),
						E('input', { 'id': 'qq-app-secret', 'class': 'mp-input', 'type': 'password', 'placeholder': qq.app_secret_set ? '已配置（留空保持不变）' : 'QQ 开放平台机器人 AppSecret' })
					]),
					E('div', { 'class': 'mp-field' }, [
						E('label', { 'class': 'mp-label' }, '目标类型'),
						E('select', { 'id': 'qq-target-type', 'class': 'mp-select' }, [
							E('option', { 'value': 'group', 'selected': qq.target_type === 'group' ? 'selected' : null }, '群聊（group）'),
							E('option', { 'value': 'c2c', 'selected': qq.target_type === 'c2c' ? 'selected' : null }, '私聊（c2c）'),
							E('option', { 'value': 'channel', 'selected': qq.target_type === 'channel' ? 'selected' : null }, '频道（channel）'),
							E('option', { 'value': 'bind', 'selected': qq.target_type === 'bind' ? 'selected' : null }, '自动绑定（给机器人发消息后写入 openid）')
						])
					]),
					E('div', { 'class': 'mp-field' }, [
						E('label', { 'class': 'mp-label' }, '目标 ID（群 / 用户 openid 或频道 id；自动绑定模式可留空）'),
						E('input', { 'id': 'qq-target-id', 'class': 'mp-input', 'value': qq.target_id || '', 'placeholder': 'OPENID / CHANNEL_ID' })
					]),
					E('div', { 'class': 'mp-field' }, [
						E('label', { 'class': 'mp-label' }, '消息格式'),
						E('select', { 'id': 'qq-msg-format', 'class': 'mp-select' }, [
							E('option', { 'value': 'auto', 'selected': qq.msg_format === 'auto' ? 'selected' : null }, '自动（Markdown 优先，失败回退纯文本）'),
							E('option', { 'value': 'markdown', 'selected': qq.msg_format === 'markdown' ? 'selected' : null }, '仅 Markdown'),
							E('option', { 'value': 'text', 'selected': qq.msg_format === 'text' ? 'selected' : null }, '仅纯文本')
						])
					]),
					E('div', { 'class': 'mp-field' }, [
						E('label', { 'class': 'mp-label' }, '只推送这些发送者（逗号分隔子串，留空不限制）'),
						E('input', { 'id': 'qq-senders', 'class': 'mp-input', 'value': qq.allowed_senders || '', 'placeholder': '例如 10086,95588' })
					]),
					E('div', { 'class': 'mp-field' }, [
						E('label', { 'class': 'mp-label' }, '管理页地址（可选，必须 https://，用于 Markdown 跳转按钮）'),
						E('input', { 'id': 'qq-admin-url', 'class': 'mp-input', 'value': qq.admin_url || '', 'placeholder': 'https://router.example/cgi-bin/luci/admin/modemd' })
					]),
					E('div', { 'class': 'mp-field' }, [
						E('label', { 'class': 'mp-label' }, '每分钟推送上限（0 = 不限，最大 60）'),
						E('input', { 'id': 'qq-max-per-minute', 'class': 'mp-input', 'type': 'number', 'min': '0', 'max': '60', 'value': String(qq.max_per_minute == null ? 20 : qq.max_per_minute) })
					]),
					E('div', { 'class': 'mp-field' }, [
						E('label', { 'class': 'mp-label' }, '定时状态巡检推送（分钟，0 = 关闭）'),
						E('input', { 'id': 'qq-status-minutes', 'class': 'mp-input', 'type': 'number', 'min': '0', 'max': '1440', 'value': String(qq.status_push_minutes == null ? 0 : qq.status_push_minutes) })
					]),
					E('div', { 'style': 'display:flex;gap:8px;flex-wrap:wrap;margin-top:12px' }, [
						E('button', {
							'class': 'mp-btn mp-btn-primary mp-btn-sm',
							'click': ui.createHandlerFn(self, function (btn) {
								var payload = {
									enabled: document.getElementById('qq-enabled').value === '1' ? '1' : '0',
									app_id: document.getElementById('qq-app-id').value || '',
									target_type: document.getElementById('qq-target-type').value,
									target_id: document.getElementById('qq-target-id').value || '',
									msg_format: document.getElementById('qq-msg-format').value,
									allowed_senders: document.getElementById('qq-senders').value || '',
									admin_url: document.getElementById('qq-admin-url').value || '',
									max_per_minute: document.getElementById('qq-max-per-minute').value || '20',
									status_push_minutes: document.getElementById('qq-status-minutes').value || '0'
								};
								var secret = (document.getElementById('qq-app-secret').value || '').trim();
								if (secret) payload.app_secret = secret;
								btn.disabled = true;
								api.post('/api/qq/set', payload).then(function () {
									ui.addNotification(null, E('p', {}, 'QQ 机器人配置已保存'), 'info');
									window.location.reload();
								}).catch(function (e) {
									ui.addNotification(null, E('p', {}, '保存失败: ' + (e.message || e)), 'error');
									btn.disabled = false;
								});
							})
						}, '保存 QQ 配置'),
						E('button', {
							'class': 'mp-btn mp-btn-ghost mp-btn-sm',
							'click': ui.createHandlerFn(self, function (btn) {
								if (!qq.configured) {
									ui.addNotification(null, E('p', {}, '请先填写并保存 AppID / AppSecret / 目标 ID'), 'warning');
									return;
								}
								if (!qq.passive_ready) {
									ui.addNotification(null, E('p', {}, 'QQ 已停止主动推送：请先在 QQ 中给机器人发送任意消息（如「状态」），5 分钟内再点测试'), 'warning');
									return;
								}
								btn.disabled = true;
								api.post('/api/qq/test', {}).then(function () {
									ui.addNotification(null, E('p', {}, '测试消息已发送'), 'info');
									btn.disabled = false;
								}).catch(function (e) {
									ui.addNotification(null, E('p', {}, '测试失败: ' + (e.message || e)), 'error');
									btn.disabled = false;
								});
							})
						}, '发送测试消息')
					]),
					E('div', { 'style': 'margin-top:14px;font-size:12px;color:var(--mp-neutral-500);line-height:1.6' }, [
						'网关：' + (qq.gateway_status || 'stopped') + (qq.gateway_error ? ('（' + qq.gateway_error + '）') : '') +
						' · 被动回复窗口：' + (qq.passive_ready ? '可用' : '等待消息') +
						' · 待发队列：' + (qq.pending_count || 0) + ' 条',
						qq.gateway_last_event ? (' · 最近入站：' + qq.gateway_last_event) : '',
						E('div', {}, '累计成功 ' + (qq.sent_ok || 0) + ' 次 / 失败 ' + (qq.sent_fail || 0) + ' 次' +
							(qq.last_send ? (' · 最近一次：' + (qq.last_send.ok ? '成功' : ('失败（' + (qq.last_send.msg || '未知') + '）')) + ' @ ' + (qq.last_send.at || '')) : '') +
							(qq.transport_ok === false ? ' · ⚠ 系统缺少 curl，HTTPS 推送不可用' : ''))
					])
				])
			])
		]);

		/* 搜索过滤绑定 */
		var searchIn = root.querySelector('#sms-search-input');
		if (searchIn) {
			searchIn.addEventListener('input', function () {
				var q = (searchIn.value || '').toLowerCase().trim();
				var filtered = list.filter(function (m) {
					return !q || (m.number && m.number.toLowerCase().indexOf(q) >= 0) || (m.content && m.content.toLowerCase().indexOf(q) >= 0);
				});
				var wrap = document.getElementById('sms-table-wrap');
				if (wrap) {
					wrap.innerHTML = '';
					wrap.appendChild(self.renderSmsTable(filtered, id));
				}
			});
		}

		/* 轮询微信扫码状态 */
		if (wechat.qr_png && !wechat.logged_in) {
			pollTimer = window.setInterval(function () {
				api.post('/api/wechat/verify').then(function (r) {
					if (r && r.state === 'logged_in') {
						window.clearInterval(pollTimer);
						ui.addNotification(null, E('p', {}, '企业微信已成功扫码登录'), 'info');
						window.location.reload();
					}
				}).catch(function () {});
			}, 3000);
		}

		return root;
	},

	switchTab: function (tabName, clickedBtn) {
		document.querySelectorAll('.mp-subtab-btn').forEach(function (b) { b.classList.remove('active'); });
		if (clickedBtn) clickedBtn.classList.add('active');

		document.getElementById('sub-sms-list').style.display = (tabName === 'list') ? 'block' : 'none';
		var wc = document.getElementById('sub-sms-wechat');
		if (wc) wc.style.display = (tabName === 'wechat') ? 'block' : 'none';
		var fw = document.getElementById('sub-sms-forward');
		if (fw) fw.style.display = (tabName === 'forward') ? 'block' : 'none';
		var qqp = document.getElementById('sub-sms-qq');
		if (qqp) qqp.style.display = (tabName === 'qq') ? 'block' : 'none';
	},

	insertTag: function (tag) {
		var area = document.getElementById('wc-template');
		if (area) {
			area.value += tag;
			area.focus();
		}
	},

	renderSmsTable: function (list, id) {
		var self = this;
		var rows = (list || []).map(function (m) {
			var isSent = (m.direction === 'sent');
			var isUnread = !isSent && (m.status === 'REC UNREAD' || m.status === '未读');
			return E('tr', {}, [
				E('td', { 'style': 'white-space:nowrap;font-size:12px;color:var(--mp-neutral-500)' }, m.timestamp || '-'),
				E('td', { 'style': 'font-family:ui-monospace,monospace;font-weight:600' }, m.number || '-'),
				E('td', { 'style': 'word-break:break-all;line-height:1.5' }, [
					m.content || '',
					m.part_total > 1 ? E('span', { 'class': 'mp-badge mp-badge-muted', 'style': 'margin-left:6px' }, m.part_seq + '/' + m.part_total) : ''
				]),
				E('td', {}, [
					isSent
						? E('span', { 'class': 'mp-badge mp-badge-primary' }, '已发送')
						: E('span', { 'class': 'mp-badge ' + (isUnread ? 'mp-badge-warning' : 'mp-badge-muted') }, isUnread ? '未读' : '已读')
				]),
				E('td', { 'style': 'text-align:right' }, [
					E('button', {
						'class': 'mp-btn mp-btn-danger mp-btn-sm',
						'click': ui.createHandlerFn(self, function (btn) {
							btn.disabled = true;
							var p = isSent
								? api.post('/api/sms/archive_delete', withSmsToken({ modem_id: id, id: m.archive_id }))
								: api.post('/api/sms/delete', withSmsToken({ modem_id: id, index: m.index }));
							p.then(function () {
								ui.addNotification(null, E('p', {}, '已删除'), 'info');
								window.location.reload();
							}).catch(function (e) {
								ui.addNotification(null, E('p', {}, '删除失败: ' + (e.message || e)), 'error');
								btn.disabled = false;
							});
						})
					}, '删除')
				])
			]);
		});

		if (!rows.length) {
			rows = [
				E('tr', {}, [
					E('td', { 'colspan': 5, 'style': 'text-align:center;color:var(--mp-neutral-500);padding:24px' }, '当前没有短信')
				])
			];
		}

		return E('table', { 'class': 'mp-table' }, [
			E('thead', {}, [
				E('tr', {}, [
					E('th', { 'style': 'width:150px' }, '时间'),
					E('th', { 'style': 'width:150px' }, '号码'),
					E('th', {}, '短信内容'),
					E('th', { 'style': 'width:80px' }, '状态'),
					E('th', { 'style': 'width:70px;text-align:right' }, '操作')
				])
			]),
			E('tbody', {}, rows)
		]);
	},

	handleSaveApply: null,
	handleSave: null,
	handleReset: null
});
