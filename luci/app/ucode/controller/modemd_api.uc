// modemd 的 LuCI 侧同源代理：把 /api/* 转发给本机 modemd（ubus 进程内调用）。
//
// ## 为什么需要它（而不是让页面直接 fetch :9527）
//
//   · 浏览器跨端口是跨源，fetch 需要 CORS + 凭据，modemd 没有（也不该）为此开洞；
//   · modemd 默认要求「登录过路由器」（require_luci_login），而 LuCI 的会话 cookie
//     带 path=/cgi-bin/luci/，浏览器不会带到别的端口；
//   · 走本机请求时 modemd 直接放行（ubus 合成请求对端固定 127.0.0.1），
//     鉴权只剩 LuCI 这一道 —— 这正是不再用 iframe/独立 WebUI 之后该有的口径。
//
// ## 传输：ubus 进程内调用（Rust/Tokio 后端，不再 fork wget）
//
// modemd 启动后在 ubusd 注册 `modemd` 对象（方法 `request`，见
// rust/src/http/ubus_bridge.rs）。控制器用 `require('ubus')` 直接调用，
// 不经 shell、不落临时文件、不解析 loopback 端口配置；后端在 Tokio 阻塞池里
// 复用与 HTTP 完全相同的 router::handle，响应体原样包在 `reply.json` 返回。
//
//   · 读：`/api/snapshot`、`/api/modems`、`/api/dial`、`/api/sms/read`、`/api/tasks/get` …
//   · 提交：`POST /api/tasks`（立即返回 task_id）、`POST /api/tasks/cancel`
//   · 慢操作一律走任务：扫小区、扫网、AT、USSD、锁频段、切 USB 模式、发短信。
//
// ## 契约（前端 modemd.api 模块唯一使用者）
//
//   GET/POST /cgi-bin/luci/admin/modemd_api/proxy
//     form: token(可选), path=/api/..., method=GET|POST, body=<JSON 串>
//   返回：后端原始 JSON 信封 `{code, msg, data}`（不解包、不改写）。
//
// 语言坑：ucode **没有 typeof 运算符**，只能用 type()（写 typeof 直接 Syntax error）。
'use strict';

let ubus = require('ubus');

const MAX_BODY = 200 * 1024;
const MAX_PATH = 2048;

// 只代理 /api/ 下的路径；与后端 ubus_bridge::valid_api_path 同口径（双重校验）。
const PATH_RE = /^\/api\/[A-Za-z0-9_\/.,?=&%:+~-]*$/;

let ubusConn = null;

function ubusConnect() {
	if (ubusConn != null)
		return ubusConn;
	try {
		ubusConn = ubus.connect();
	}
	catch (e) {
		ubusConn = null;
	}
	return ubusConn;
}

function fail(status, msg) {
	http.status(status, status == 400 ? 'Bad Request' : 'Bad Gateway');
	http.prepare_content('application/json; charset=UTF-8');
	http.write_json({ code: -1, data: null, msg: msg });
}

// 调后端一次；连接失效（ubusd 重启/对象重建）时清空重连再试一次。
function callBackend(args) {
	for (let attempt = 0; attempt < 2; attempt++) {
		let conn = ubusConnect();
		if (conn == null)
			continue;
		try {
			let reply = conn.call('modemd', 'request', args);
			if (reply != null)
				return reply;
			ubusConn = null;
		}
		catch (e) {
			ubusConn = null;
		}
	}
	return null;
}

return {
	action_proxy: function() {
		let path = http.formvalue('path');
		if (type(path) != 'string' || length(path) > MAX_PATH || !match(path, PATH_RE))
			return fail(400, 'path 必须是以 /api/ 开头的接口路径');

		// method 只认 GET / POST：别的动词（DELETE/PUT）modemd 也不用。
		let method = http.formvalue('method');
		if (type(method) != 'string' || method == '')
			method = http.getenv('REQUEST_METHOD') ?? 'GET';
		method = uc(method);

		let body = '';
		if (method == 'POST') {
			body = http.formvalue('body');
			if (type(body) != 'string')
				body = '{}';
			if (length(body) > MAX_BODY)
				return fail(400, '请求体过大');
		}
		else if (method != 'GET') {
			return fail(400, 'method 只支持 GET / POST');
		}

		let reply = callBackend({ path: path, method: method, body: body });
		if (reply == null || type(reply.json) != 'string' || length(reply.json) == 0)
			return fail(502, 'modemd 无响应（ubus 对象 modemd 未注册或后端未就绪）');

		// 后端返回的是完整 JSON 信封原文：原样写出，保留 null 字段与既有契约。
		http.prepare_content('application/json; charset=UTF-8');
		http.write(reply.json);
	}
};
