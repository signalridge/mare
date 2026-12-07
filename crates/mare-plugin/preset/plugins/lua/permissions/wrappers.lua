-- permissions.wrappers: execution wrapper option specs and argv unwrapping helpers;
-- part of the `permissions` plugin (plugins/permissions.lua), loaded by permissions.rules.
return function(D)
	local exe_key = D.argv.exe_key

	local function bin_name(w)
		return type(w) == "string" and w:match("[^/\\]+$") or nil
	end
	local BASH_BINS = { bash = true, sh = true, zsh = true, dash = true, ksh = true, ash = true }
	local PS_BINS = { pwsh = true, powershell = true, cmd = true }
	local SETARCH_EXACT = {
		uname26 = true,
		linux32 = true,
		linux64 = true,
		i386 = true,
		i486 = true,
		i586 = true,
		i686 = true,
		athlon = true,
		x86_64 = true,
		x86 = true,
		ia64 = true,
		m68k = true,
		generic = true,
		["32bit"] = true,
	}
	local SETARCH_PREFIXES = {
		"arm",
		"aarch64",
		"ppc",
		"powerpc",
		"s390",
		"mips",
		"sparc",
		"riscv",
		"loongarch",
		"alpha",
		"parisc",
		"hppa",
		"tile",
	}
	local function is_setarch_arch(tok)
		if type(tok) ~= "string" then
			return false
		end
		if SETARCH_EXACT[tok] then
			return true
		end
		for _, p in ipairs(SETARCH_PREFIXES) do
			if tok:sub(1, #p) == p then
				return true
			end
		end
		return tok:match("^sh%d") ~= nil
	end
	local WRAPPER_SPECS = {
		sudo = {
			val_short = { u = 1, g = 1, U = 1, C = 1, D = 1, h = 1, p = 1, r = 1, t = 1, T = 1, R = 1, c = 1 },
			val_long = {
				user = 1,
				group = 1,
				["other-user"] = 1,
				["close-from"] = 1,
				chdir = 1,
				host = 1,
				prompt = 1,
				role = 1,
				type = 1,
				["command-timeout"] = 1,
				chroot = 1,
				["login-class"] = 1,
			},
			bool_short = {
				A = 1,
				b = 1,
				B = 1,
				E = 1,
				e = 1,
				H = 1,
				h = 1,
				i = 1,
				k = 1,
				K = 1,
				l = 1,
				n = 1,
				P = 1,
				S = 1,
				s = 1,
				V = 1,
				v = 1,
			},
			bool_long = {
				askpass = 1,
				background = 1,
				bell = 1,
				edit = 1,
				help = 1,
				list = 1,
				login = 1,
				["non-interactive"] = 1,
				["preserve-env"] = 1,
				["preserve-groups"] = 1,
				["remove-timestamp"] = 1,
				["reset-timestamp"] = 1,
				["set-home"] = 1,
				shell = 1,
				stdin = 1,
				validate = 1,
				version = 1,
			},
			env_assign = true,
		},
		doas = { val_short = { u = 1, C = 1 }, bool_short = { L = 1, n = 1, s = 1 } },
		su = {
			val_short = { c = 1, g = 1, G = 1, s = 1, w = 1 },
			val_long = {
				command = 1,
				group = 1,
				["supp-group"] = 1,
				shell = 1,
				["whitelist-environment"] = 1,
				["session-command"] = 1,
			},
			bool_short = { f = 1, h = 1, l = 1, m = 1, p = 1, P = 1, V = 1 },
			bool_long = {
				fast = 1,
				help = 1,
				login = 1,
				["preserve-environment"] = 1,
				pty = 1,
				version = 1,
			},
			abort_short = { c = 1 },
			abort_long = { command = 1, ["session-command"] = 1 },
			abort_strict = true,
			allow_bare_dash = true,
		},
		env = {
			val_short = { u = 1, C = 1, P = 1, a = 1 },
			val_long = { unset = 1, chdir = 1, argv0 = 1 },
			bool_short = { i = 1, ["0"] = 1, v = 1 },
			bool_long = {
				["ignore-environment"] = 1,
				null = 1,
				["split-string"] = 1,
				["block-signal"] = 1,
				["default-signal"] = 1,
				["ignore-signal"] = 1,
				["list-signal-handling"] = 1,
				debug = 1,
				help = 1,
				version = 1,
			},
			env_assign = true,
			allow_bare_dash = true,
		},
		nice = {
			val_short = { n = 1 },
			val_long = { adjustment = 1 },
			bool_long = { help = 1, version = 1 },
		},
		timeout = {
			val_short = { k = 1, s = 1 },
			val_long = { signal = 1, ["kill-after"] = 1 },
			bool_short = { v = 1 },
			bool_long = { ["preserve-status"] = 1, foreground = 1, verbose = 1, help = 1, version = 1 },
			pos_skip = 1,
		},
		chroot = {
			val_long = { userspec = 1, groups = 1 },
			bool_long = { ["skip-chdir"] = 1, help = 1, version = 1 },
			pos_skip = 1,
		},
		flock = {
			val_short = { c = 1, E = 1, w = 1 },
			val_long = { command = 1, ["conflict-exit-code"] = 1, timeout = 1 },
			bool_short = { n = 1, s = 1, x = 1, e = 1, u = 1, o = 1, F = 1, h = 1, V = 1 },
			bool_long = {
				nonblock = 1,
				shared = 1,
				exclusive = 1,
				unlock = 1,
				close = 1,
				["no-fork"] = 1,
				verbose = 1,
				help = 1,
				version = 1,
			},
			abort_short = { c = 1 },
			abort_long = { command = 1 },
			pos_skip = 1,
		},
		xargs = {
			val_short = { I = 1, L = 1, n = 1, P = 1, s = 1, d = 1, E = 1, a = 1 },
			val_long = {
				["arg-file"] = 1,
				delimiter = 1,
				["max-args"] = 1,
				["max-chars"] = 1,
				["max-lines"] = 1,
				["max-procs"] = 1,
				["process-slot-var"] = 1,
			},
			bool_short = { ["0"] = 1, e = 1, h = 1, i = 1, l = 1, o = 1, p = 1, r = 1, t = 1, V = 1, x = 1 },
			bool_long = {
				eof = 1,
				exit = 1,
				help = 1,
				interactive = 1,
				["no-run-if-empty"] = 1,
				null = 1,
				["open-tty"] = 1,
				replace = 1,
				["show-limits"] = 1,
				verbose = 1,
				version = 1,
			},
		},
		exec = { val_short = { a = 1 }, bool_short = { c = 1, l = 1 } },
		stdbuf = {
			val_short = { i = 1, o = 1, e = 1 },
			val_long = { input = 1, output = 1, error = 1 },
			bool_long = { help = 1, version = 1 },
		},
		ionice = {
			val_short = { c = 1, n = 1, p = 1, P = 1, u = 1 },
			val_long = { class = 1, classdata = 1, pid = 1, pgid = 1, uid = 1 },
			bool_short = { t = 1, h = 1, V = 1 },
			bool_long = { ignore = 1, help = 1, version = 1 },
			abort_short = { p = 1, P = 1, u = 1 },
			abort_long = { pid = 1, pgid = 1, uid = 1 },
		},
		taskset = {
			bool_short = { a = 1, c = 1, h = 1, V = 1 },
			bool_long = { ["all-tasks"] = 1, ["cpu-list"] = 1, pid = 1, raw = 1, help = 1, version = 1 },
			abort_short = { p = 1 },
			abort_long = { pid = 1 },
			pos_skip = 1,
		},
		chrt = {
			val_short = { T = 1, P = 1, D = 1 },
			val_long = { ["sched-runtime"] = 1, ["sched-period"] = 1, ["sched-deadline"] = 1 },
			bool_short = { a = 1, b = 1, d = 1, f = 1, h = 1, i = 1, m = 1, o = 1, p = 1, r = 1, R = 1, v = 1, V = 1 },
			bool_long = {
				["all-tasks"] = 1,
				batch = 1,
				deadline = 1,
				fifo = 1,
				help = 1,
				idle = 1,
				max = 1,
				other = 1,
				pid = 1,
				["reset-on-fork"] = 1,
				rr = 1,
				verbose = 1,
				version = 1,
			},
			abort_short = { p = 1, m = 1 },
			abort_long = { pid = 1, max = 1 },
			pos_skip = 1,
		},
		setsid = {
			bool_short = { c = 1, f = 1, h = 1, V = 1, w = 1 },
			bool_long = { ctty = 1, fork = 1, help = 1, version = 1, wait = 1 },
		},
		watch = {
			val_short = { n = 1 },
			val_long = { interval = 1 },
			bool_short = { b = 1, c = 1, d = 1, e = 1, g = 1, h = 1, p = 1, t = 1, v = 1, w = 1, x = 1 },
			bool_long = {
				beep = 1,
				chgexit = 1,
				color = 1,
				differences = 1,
				errexit = 1,
				exec = 1,
				help = 1,
				["no-title"] = 1,
				["no-wrap"] = 1,
				precise = 1,
				version = 1,
			},
		},
		unshare = {
			val_short = { R = 1, w = 1, S = 1, G = 1 },
			val_long = {
				boottime = 1,
				["map-group"] = 1,
				["map-user"] = 1,
				monotonic = 1,
				propagation = 1,
				root = 1,
				setgid = 1,
				setgroups = 1,
				setuid = 1,
				wd = 1,
			},
			bool_short = { m = 1, u = 1, i = 1, n = 1, p = 1, U = 1, C = 1, T = 1, f = 1, r = 1, c = 1, h = 1, V = 1 },
			bool_long = {
				cgroup = 1,
				fork = 1,
				help = 1,
				ipc = 1,
				["keep-caps"] = 1,
				["kill-child"] = 1,
				["map-current-user"] = 1,
				["map-root-user"] = 1,
				mount = 1,
				["mount-proc"] = 1,
				net = 1,
				pid = 1,
				time = 1,
				user = 1,
				uts = 1,
				version = 1,
			},
		},
		["systemd-run"] = {
			val_short = { H = 1, M = 1, u = 1, p = 1, E = 1 },
			val_long = {
				description = 1,
				gid = 1,
				host = 1,
				machine = 1,
				nice = 1,
				["on-active"] = 1,
				["on-boot"] = 1,
				["on-calendar"] = 1,
				["on-startup"] = 1,
				["on-unit-active"] = 1,
				["on-unit-inactive"] = 1,
				["path-property"] = 1,
				property = 1,
				["service-type"] = 1,
				setenv = 1,
				slice = 1,
				["socket-property"] = 1,
				["timer-property"] = 1,
				uid = 1,
				unit = 1,
				["working-directory"] = 1,
			},
			bool_short = { d = 1, G = 1, h = 1, P = 1, q = 1, r = 1, S = 1, t = 1 },
			bool_long = {
				collect = 1,
				help = 1,
				["no-ask-password"] = 1,
				["no-block"] = 1,
				["on-clock-change"] = 1,
				["on-timezone-change"] = 1,
				pipe = 1,
				pty = 1,
				quiet = 1,
				["remain-after-exit"] = 1,
				["same-dir"] = 1,
				scope = 1,
				["send-sighup"] = 1,
				shell = 1,
				["slice-inherit"] = 1,
				system = 1,
				user = 1,
				version = 1,
				wait = 1,
			},
		},
		parallel = {
			val_short = { j = 1, P = 1, n = 1, N = 1, L = 1, I = 1, J = 1, E = 1, S = 1, C = 1, d = 1, a = 1 },
			val_long = {
				jobs = 1,
				["max-procs"] = 1,
				["max-args"] = 1,
				["max-lines"] = 1,
				sshlogin = 1,
				sshloginfile = 1,
				slf = 1,
				workdir = 1,
				wd = 1,
				results = 1,
				res = 1,
				tagstring = 1,
				colsep = 1,
				delimiter = 1,
				tmux = 1,
				eta = 1,
				joblog = 1,
				retries = 1,
				delay = 1,
				timeout = 1,
				memfree = 1,
				limit = 1,
				load = 1,
				noswap = 1,
				nice = 1,
				["arg-file"] = 1,
				basefile = 1,
				bf = 1,
				transferfile = 1,
				tf = 1,
				["return"] = 1,
				cleanup = 1,
				env = 1,
				filter = 1,
				header = 1,
				pipepart = 1,
				block = 1,
				blocksize = 1,
				recstart = 1,
				recend = 1,
				rpl = 1,
			},
			bool_long = {
				bar = 1,
				bibtex = 1,
				citation = 1,
				["dry-run"] = 1,
				gnu = 1,
				group = 1,
				halt = 1,
				["halt-on-error"] = 1,
				help = 1,
				["keep-order"] = 1,
				["line-buffer"] = 1,
				linebuffer = 1,
				["no-run-if-empty"] = 1,
				null = 1,
				pipe = 1,
				progress = 1,
				quiet = 1,
				quote = 1,
				silent = 1,
				tag = 1,
				tollefson = 1,
				tty = 1,
				ungroup = 1,
				["use-cpus-instead-of-cores"] = 1,
				verbose = 1,
				version = 1,
				["will-cite"] = 1,
				xapply = 1,
				xargs = 1,
			},
			stop_tokens = { [":::"] = 1, ["::::"] = 1 },
		},
		script = {
			val_short = { I = 1, O = 1, B = 1, T = 1, m = 1, E = 1, o = 1, c = 1 },
			val_long = {
				["log-in"] = 1,
				["log-out"] = 1,
				["log-io"] = 1,
				["log-timing"] = 1,
				["logging-format"] = 1,
				echo = 1,
				["output-limit"] = 1,
				command = 1,
			},
			bool_short = { a = 1, e = 1, f = 1, h = 1, q = 1, t = 1, V = 1 },
			bool_long = {
				append = 1,
				flush = 1,
				force = 1,
				help = 1,
				quiet = 1,
				["return"] = 1,
				timing = 1,
				version = 1,
			},
			abort_short = { c = 1 },
			abort_long = { command = 1 },
			pos_skip = 1,
		},
		command = { bool_short = { p = 1, v = 1, V = 1 } },
		time = {
			val_short = { f = 1, o = 1 },
			val_long = { format = 1, output = 1 },
			bool_short = { a = 1, h = 1, p = 1, q = 1, v = 1, V = 1 },
			bool_long = { append = 1, help = 1, portability = 1, quiet = 1, verbose = 1, version = 1 },
		},
		nohup = { bool_long = { help = 1, version = 1 } },
		chronic = {},
		busybox = {},
		builtin = {},
		coproc = {},
		eatmydata = {},
		strace = {
			val_short = {
				a = 1,
				b = 1,
				e = 1,
				E = 1,
				I = 1,
				O = 1,
				o = 1,
				p = 1,
				P = 1,
				s = 1,
				S = 1,
				u = 1,
				U = 1,
				X = 1,
			},
			val_long = {
				attach = 1,
				columns = 1,
				["const-print-style"] = 1,
				["detach-on"] = 1,
				env = 1,
				fault = 1,
				inject = 1,
				interruptible = 1,
				output = 1,
				signal = 1,
				status = 1,
				["string-limit"] = 1,
				["summary-columns"] = 1,
				["summary-sort-by"] = 1,
				["summary-syscall-overhead"] = 1,
				trace = 1,
				["trace-path"] = 1,
				user = 1,
			},
			bool_short = {
				A = 1,
				c = 1,
				C = 1,
				d = 1,
				D = 1,
				f = 1,
				h = 1,
				i = 1,
				k = 1,
				n = 1,
				q = 1,
				r = 1,
				t = 1,
				T = 1,
				v = 1,
				V = 1,
				w = 1,
				x = 1,
				y = 1,
				Y = 1,
				z = 1,
				Z = 1,
			},
			bool_long = {
				["absolute-timestamps"] = 1,
				daemonize = 1,
				debug = 1,
				["decode-fds"] = 1,
				["decode-pids"] = 1,
				["failed-only"] = 1,
				["follow-forks"] = 1,
				help = 1,
				["instruction-pointer"] = 1,
				["no-abbrev"] = 1,
				["output-append-mode"] = 1,
				["output-separately"] = 1,
				quiet = 1,
				["relative-timestamps"] = 1,
				["seccomp-bpf"] = 1,
				["stack-traces"] = 1,
				["strings-in-hex"] = 1,
				["successful-only"] = 1,
				summary = 1,
				["summary-only"] = 1,
				["summary-wall-clock"] = 1,
				["syscall-number"] = 1,
				["syscall-times"] = 1,
				version = 1,
			},
		},
		ltrace = {
			val_short = { a = 1, A = 1, D = 1, e = 1, F = 1, l = 1, n = 1, o = 1, p = 1, s = 1, u = 1, w = 1, x = 1 },
			val_long = {
				align = 1,
				arraylen = 1,
				config = 1,
				debug = 1,
				expr = 1,
				filter = 1,
				indent = 1,
				library = 1,
				output = 1,
				pid = 1,
				strsize = 1,
				username = 1,
				where = 1,
			},
			bool_short = { b = 1, c = 1, C = 1, f = 1, h = 1, i = 1, L = 1, r = 1, S = 1, t = 1, T = 1, V = 1 },
			bool_long = {
				demangle = 1,
				help = 1,
				["instruction-pointer"] = 1,
				["no-signals"] = 1,
				syscalls = 1,
				version = 1,
			},
		},
		nsenter = {
			val_short = { t = 1, S = 1, G = 1 },
			opt_val_short = { m = 1, u = 1, i = 1, n = 1, p = 1, C = 1, U = 1, T = 1, r = 1, w = 1 },
			val_long = { target = 1, setuid = 1, setgid = 1 },
			bool_short = {
				a = 1,
				m = 1,
				u = 1,
				i = 1,
				n = 1,
				p = 1,
				C = 1,
				U = 1,
				T = 1,
				r = 1,
				w = 1,
				F = 1,
				Z = 1,
				h = 1,
				V = 1,
			},
			bool_long = {
				all = 1,
				cgroup = 1,
				["follow-context"] = 1,
				help = 1,
				ipc = 1,
				mount = 1,
				net = 1,
				["no-fork"] = 1,
				pid = 1,
				["preserve-credentials"] = 1,
				root = 1,
				time = 1,
				user = 1,
				uts = 1,
				version = 1,
				wd = 1,
			},
		},
		rlwrap = {
			val_short = {
				b = 1,
				C = 1,
				D = 1,
				f = 1,
				g = 1,
				H = 1,
				l = 1,
				M = 1,
				O = 1,
				P = 1,
				q = 1,
				s = 1,
				S = 1,
				t = 1,
				w = 1,
				z = 1,
			},
			val_long = {
				["break-chars"] = 1,
				["command-name"] = 1,
				file = 1,
				filter = 1,
				["forget-matching"] = 1,
				histsize = 1,
				["history-filename"] = 1,
				["history-no-dupes"] = 1,
				logfile = 1,
				["multi-line-ext"] = 1,
				["only-cook"] = 1,
				["pre-given"] = 1,
				["prompt-colour"] = 1,
				["quote-characters"] = 1,
				["set-term-name"] = 1,
				["substitute-prompt"] = 1,
				["wait-before-prompt"] = 1,
			},
			bool_short = {
				a = 1,
				A = 1,
				c = 1,
				h = 1,
				i = 1,
				I = 1,
				m = 1,
				n = 1,
				N = 1,
				o = 1,
				p = 1,
				r = 1,
				R = 1,
				v = 1,
				W = 1,
			},
			bool_long = {
				["always-readline"] = 1,
				["ansi-color-aware"] = 1,
				["case-insensitive"] = 1,
				["complete-filenames"] = 1,
				help = 1,
				["multi-line"] = 1,
				["no-children"] = 1,
				["no-warnings"] = 1,
				["one-shot"] = 1,
				["pass-sigint-as-sigterm"] = 1,
				polling = 1,
				remember = 1,
				renice = 1,
				version = 1,
			},
		},
		prlimit = {
			val_short = { p = 1, o = 1 },
			opt_val_short = {
				c = 1,
				d = 1,
				e = 1,
				f = 1,
				i = 1,
				l = 1,
				m = 1,
				n = 1,
				q = 1,
				r = 1,
				s = 1,
				t = 1,
				u = 1,
				v = 1,
				x = 1,
				y = 1,
			},
			val_long = { pid = 1, output = 1 },
			bool_short = {
				c = 1,
				d = 1,
				e = 1,
				f = 1,
				i = 1,
				l = 1,
				m = 1,
				n = 1,
				q = 1,
				r = 1,
				s = 1,
				t = 1,
				u = 1,
				v = 1,
				x = 1,
				y = 1,
				h = 1,
				V = 1,
			},
			bool_long = {
				as = 1,
				core = 1,
				cpu = 1,
				data = 1,
				fsize = 1,
				help = 1,
				locks = 1,
				memlock = 1,
				msgqueue = 1,
				nice = 1,
				nofile = 1,
				noheadings = 1,
				nproc = 1,
				raw = 1,
				rss = 1,
				rtprio = 1,
				rttime = 1,
				sigpending = 1,
				stack = 1,
				verbose = 1,
				version = 1,
			},
			abort_short = { p = 1 },
			abort_long = { pid = 1 },
		},
		setarch = {
			bool_short = {
				B = 1,
				F = 1,
				I = 1,
				L = 1,
				R = 1,
				S = 1,
				T = 1,
				X = 1,
				Z = 1,
				["3"] = 1,
				v = 1,
				h = 1,
				V = 1,
			},
			bool_long = {
				["32bit"] = 1,
				["3gb"] = 1,
				["4gb"] = 1,
				["addr-compat-layout"] = 1,
				["addr-no-randomize"] = 1,
				["fdpic-funcptrs"] = 1,
				help = 1,
				list = 1,
				["mmap-page-zero"] = 1,
				["read-implies-exec"] = 1,
				["short-inode"] = 1,
				["sticky-timeouts"] = 1,
				["uname-2.6"] = 1,
				verbose = 1,
				version = 1,
				["whole-seconds"] = 1,
			},
			abort_long = { list = 1 },
			pos_skip = 1,
			pos_skip_pred = is_setarch_arch,
		},
		linux64 = {
			bool_short = {
				B = 1,
				F = 1,
				I = 1,
				L = 1,
				R = 1,
				S = 1,
				T = 1,
				X = 1,
				Z = 1,
				["3"] = 1,
				v = 1,
				h = 1,
				V = 1,
			},
			bool_long = {
				["32bit"] = 1,
				["3gb"] = 1,
				["4gb"] = 1,
				["addr-compat-layout"] = 1,
				["addr-no-randomize"] = 1,
				["fdpic-funcptrs"] = 1,
				help = 1,
				list = 1,
				["mmap-page-zero"] = 1,
				["read-implies-exec"] = 1,
				["short-inode"] = 1,
				["sticky-timeouts"] = 1,
				["uname-2.6"] = 1,
				verbose = 1,
				version = 1,
				["whole-seconds"] = 1,
			},
			abort_long = { list = 1 },
		},
		linux32 = {
			bool_short = {
				B = 1,
				F = 1,
				I = 1,
				L = 1,
				R = 1,
				S = 1,
				T = 1,
				X = 1,
				Z = 1,
				["3"] = 1,
				v = 1,
				h = 1,
				V = 1,
			},
			bool_long = {
				["32bit"] = 1,
				["3gb"] = 1,
				["4gb"] = 1,
				["addr-compat-layout"] = 1,
				["addr-no-randomize"] = 1,
				["fdpic-funcptrs"] = 1,
				help = 1,
				list = 1,
				["mmap-page-zero"] = 1,
				["read-implies-exec"] = 1,
				["short-inode"] = 1,
				["sticky-timeouts"] = 1,
				["uname-2.6"] = 1,
				verbose = 1,
				version = 1,
				["whole-seconds"] = 1,
			},
			abort_long = { list = 1 },
		},
		x86_64 = {
			bool_short = {
				B = 1,
				F = 1,
				I = 1,
				L = 1,
				R = 1,
				S = 1,
				T = 1,
				X = 1,
				Z = 1,
				["3"] = 1,
				v = 1,
				h = 1,
				V = 1,
			},
			bool_long = {
				["32bit"] = 1,
				["3gb"] = 1,
				["4gb"] = 1,
				["addr-compat-layout"] = 1,
				["addr-no-randomize"] = 1,
				["fdpic-funcptrs"] = 1,
				help = 1,
				list = 1,
				["mmap-page-zero"] = 1,
				["read-implies-exec"] = 1,
				["short-inode"] = 1,
				["sticky-timeouts"] = 1,
				["uname-2.6"] = 1,
				verbose = 1,
				version = 1,
				["whole-seconds"] = 1,
			},
			abort_long = { list = 1 },
		},
		i386 = {
			bool_short = {
				B = 1,
				F = 1,
				I = 1,
				L = 1,
				R = 1,
				S = 1,
				T = 1,
				X = 1,
				Z = 1,
				["3"] = 1,
				v = 1,
				h = 1,
				V = 1,
			},
			bool_long = {
				["32bit"] = 1,
				["3gb"] = 1,
				["4gb"] = 1,
				["addr-compat-layout"] = 1,
				["addr-no-randomize"] = 1,
				["fdpic-funcptrs"] = 1,
				help = 1,
				list = 1,
				["mmap-page-zero"] = 1,
				["read-implies-exec"] = 1,
				["short-inode"] = 1,
				["sticky-timeouts"] = 1,
				["uname-2.6"] = 1,
				verbose = 1,
				version = 1,
				["whole-seconds"] = 1,
			},
			abort_long = { list = 1 },
		},
		i686 = {
			bool_short = {
				B = 1,
				F = 1,
				I = 1,
				L = 1,
				R = 1,
				S = 1,
				T = 1,
				X = 1,
				Z = 1,
				["3"] = 1,
				v = 1,
				h = 1,
				V = 1,
			},
			bool_long = {
				["32bit"] = 1,
				["3gb"] = 1,
				["4gb"] = 1,
				["addr-compat-layout"] = 1,
				["addr-no-randomize"] = 1,
				["fdpic-funcptrs"] = 1,
				help = 1,
				list = 1,
				["mmap-page-zero"] = 1,
				["read-implies-exec"] = 1,
				["short-inode"] = 1,
				["sticky-timeouts"] = 1,
				["uname-2.6"] = 1,
				verbose = 1,
				version = 1,
				["whole-seconds"] = 1,
			},
			abort_long = { list = 1 },
		},
		uname26 = {
			bool_short = {
				B = 1,
				F = 1,
				I = 1,
				L = 1,
				R = 1,
				S = 1,
				T = 1,
				X = 1,
				Z = 1,
				["3"] = 1,
				v = 1,
				h = 1,
				V = 1,
			},
			bool_long = {
				["32bit"] = 1,
				["3gb"] = 1,
				["4gb"] = 1,
				["addr-compat-layout"] = 1,
				["addr-no-randomize"] = 1,
				["fdpic-funcptrs"] = 1,
				help = 1,
				list = 1,
				["mmap-page-zero"] = 1,
				["read-implies-exec"] = 1,
				["short-inode"] = 1,
				["sticky-timeouts"] = 1,
				["uname-2.6"] = 1,
				verbose = 1,
				version = 1,
				["whole-seconds"] = 1,
			},
			abort_long = { list = 1 },
		},
		setpriv = {
			val_long = {
				["ambient-caps"] = 1,
				["apparmor-profile"] = 1,
				["bounding-set"] = 1,
				egid = 1,
				euid = 1,
				groups = 1,
				["inh-caps"] = 1,
				pdeathsig = 1,
				regid = 1,
				reuid = 1,
				rgid = 1,
				ruid = 1,
				securebits = 1,
				["selinux-label"] = 1,
			},
			bool_short = { d = 1, h = 1, V = 1 },
			bool_long = {
				["clear-groups"] = 1,
				dump = 1,
				help = 1,
				["init-groups"] = 1,
				["keep-groups"] = 1,
				nnp = 1,
				["no-new-privs"] = 1,
				["reset-env"] = 1,
				version = 1,
			},
			abort_short = { d = 1 },
			abort_long = { dump = 1 },
		},
		runuser = {
			val_short = { c = 1, g = 1, G = 1, s = 1, u = 1, w = 1 },
			val_long = {
				command = 1,
				group = 1,
				["session-command"] = 1,
				shell = 1,
				["supp-group"] = 1,
				user = 1,
				["whitelist-environment"] = 1,
			},
			bool_short = { f = 1, h = 1, l = 1, m = 1, p = 1, P = 1, V = 1 },
			bool_long = {
				fast = 1,
				help = 1,
				login = 1,
				["preserve-environment"] = 1,
				pty = 1,
				version = 1,
			},
			abort_short = { c = 1 },
			abort_long = { command = 1, ["session-command"] = 1 },
			abort_strict = true,
			allow_bare_dash = true,
		},
		pkexec = {
			val_long = { user = 1 },
			bool_short = { h = 1 },
			bool_long = { ["disable-internal-agent"] = 1, help = 1, ["keep-cwd"] = 1, version = 1 },
		},
		sg = {
			val_short = { c = 1 },
			abort_short = { c = 1 },
			abort_strict = true,
			allow_bare_dash = true,
			pos_skip = 1,
		},
		firejail = {
			bool_long = {
				["allow-debuggers"] = 1,
				allusers = 1,
				apparmor = 1,
				caps = 1,
				["dbus-system"] = 1,
				["dbus-user"] = 1,
				debug = 1,
				["deterministic-exit-code"] = 1,
				["disable-mnt"] = 1,
				help = 1,
				ignore = 1,
				["ipc-namespace"] = 1,
				["machine-id"] = 1,
				["memory-deny-write-execute"] = 1,
				netfilter = 1,
				no3d = 1,
				noblacklist = 1,
				nodbus = 1,
				nodvd = 1,
				nogroups = 1,
				nonewprivs = 1,
				noprofile = 1,
				noroot = 1,
				nosound = 1,
				notv = 1,
				nou2f = 1,
				novideo = 1,
				nowheel = 1,
				overlay = 1,
				["overlay-tmpfs"] = 1,
				private = 1,
				["private-bin"] = 1,
				["private-cwd"] = 1,
				["private-dev"] = 1,
				["private-etc"] = 1,
				["private-home"] = 1,
				["private-lib"] = 1,
				["private-opt"] = 1,
				["private-srv"] = 1,
				["private-tmp"] = 1,
				quiet = 1,
				["read-only"] = 1,
				["read-write"] = 1,
				seccomp = 1,
				shell = 1,
				tracelog = 1,
				version = 1,
				["writable-etc"] = 1,
				["writable-run-user"] = 1,
				["writable-var"] = 1,
				["writable-var-log"] = 1,
				x11 = 1,
			},
		},
		bwrap = {
			val_long = {
				["add-seccomp"] = 1,
				args = 1,
				["block-fd"] = 1,
				["cap-add"] = 1,
				["cap-drop"] = 1,
				chdir = 1,
				dev = 1,
				dir = 1,
				["exec-label"] = 1,
				["file-label"] = 1,
				gid = 1,
				hostname = 1,
				["info-fd"] = 1,
				["json-status-fd"] = 1,
				["lock-file"] = 1,
				mqueue = 1,
				["overlay-src"] = 1,
				perms = 1,
				pidns = 1,
				proc = 1,
				["remount-ro"] = 1,
				["ro-overlay"] = 1,
				seccomp = 1,
				size = 1,
				["sync-fd"] = 1,
				["tmp-overlay"] = 1,
				tmpfs = 1,
				uid = 1,
				unsetenv = 1,
				userns = 1,
				["userns-block-fd"] = 1,
				userns2 = 1,
			},
			val2_long = {
				bind = 1,
				["bind-data"] = 1,
				["bind-fd"] = 1,
				["bind-try"] = 1,
				chmod = 1,
				["dev-bind"] = 1,
				["dev-bind-try"] = 1,
				file = 1,
				["ro-bind"] = 1,
				["ro-bind-data"] = 1,
				["ro-bind-fd"] = 1,
				["ro-bind-try"] = 1,
				setenv = 1,
				symlink = 1,
			},
			val3_long = {
				overlay = 1,
			},
			bool_long = {
				["as-pid-1"] = 1,
				["assert-userns-disabled"] = 1,
				clearenv = 1,
				["die-with-parent"] = 1,
				["disable-userns"] = 1,
				help = 1,
				["level-prefix"] = 1,
				["new-session"] = 1,
				["share-net"] = 1,
				["unshare-all"] = 1,
				["unshare-cgroup"] = 1,
				["unshare-cgroup-try"] = 1,
				["unshare-ipc"] = 1,
				["unshare-net"] = 1,
				["unshare-pid"] = 1,
				["unshare-user"] = 1,
				["unshare-user-try"] = 1,
				["unshare-uts"] = 1,
				version = 1,
			},
		},
		numactl = {
			val_short = { C = 1, N = 1, i = 1, m = 1, p = 1 },
			val_long = {
				cpunodebind = 1,
				file = 1,
				interleave = 1,
				length = 1,
				membind = 1,
				offset = 1,
				physcpubind = 1,
				preferred = 1,
				shm = 1,
			},
			bool_short = { a = 1, H = 1, l = 1, s = 1, h = 1, V = 1 },
			bool_long = {
				all = 1,
				balancing = 1,
				dump = 1,
				["dump-nodes"] = 1,
				hardware = 1,
				help = 1,
				huge = 1,
				localalloc = 1,
				show = 1,
				strict = 1,
				touch = 1,
				verify = 1,
				version = 1,
			},
			abort_short = { H = 1, s = 1 },
			abort_long = { hardware = 1, show = 1 },
		},
		fakeroot = {
			val_short = { l = 1, f = 1, i = 1, s = 1, b = 1 },
			val_long = { faked = 1, ["fd-base"] = 1, lib = 1 },
			bool_short = { u = 1, h = 1, v = 1 },
			bool_long = { help = 1, ["unknown-is-real"] = 1, version = 1 },
		},
		["dbus-run-session"] = {
			val_long = { ["config-file"] = 1, ["dbus-daemon"] = 1 },
			bool_long = { help = 1, version = 1 },
		},
		["xvfb-run"] = {
			val_short = { e = 1, f = 1, n = 1, p = 1, s = 1, w = 1 },
			val_long = {
				["auth-file"] = 1,
				["error-file"] = 1,
				["server-args"] = 1,
				["server-num"] = 1,
				wait = 1,
				["xauth-protocol"] = 1,
			},
			bool_short = { a = 1, d = 1, h = 1, l = 1 },
			bool_long = { ["auto-display"] = 1, ["auto-servernum"] = 1, help = 1, ["listen-tcp"] = 1 },
		},
		caffeinate = {
			val_short = { t = 1, w = 1 },
			bool_short = { d = 1, i = 1, m = 1, s = 1, u = 1 },
		},
		cpulimit = {
			val_short = { l = 1, p = 1, e = 1, P = 1, c = 1 },
			val_long = { cpu = 1, exe = 1, limit = 1, path = 1, pid = 1 },
			bool_short = { v = 1, z = 1, q = 1, b = 1, i = 1, m = 1, h = 1 },
			bool_long = {
				background = 1,
				help = 1,
				["include-children"] = 1,
				lazy = 1,
				["monitor-forks"] = 1,
				quiet = 1,
				verbose = 1,
			},
			abort_short = { p = 1, e = 1, P = 1 },
			abort_long = { exe = 1, path = 1, pid = 1 },
		},
		faketime = {
			bool_short = { f = 1, m = 1, v = 1 },
			bool_long = {
				["exclude-monotonic"] = 1,
				["follow-clock"] = 1,
				help = 1,
				multithreading = 1,
				verbose = 1,
				version = 1,
			},
			pos_skip = 1,
		},
		proxychains = { val_short = { f = 1 }, bool_short = { q = 1 } },
		proxychains4 = { val_short = { f = 1 }, bool_short = { q = 1 } },
		torsocks = {
			val_short = { u = 1, p = 1, a = 1, P = 1, c = 1 },
			val_long = { address = 1, config = 1, pass = 1, port = 1, user = 1 },
			bool_short = { h = 1, d = 1, i = 1 },
			bool_long = { debug = 1, help = 1, isolate = 1, shell = 1, version = 1 },
		},
		valgrind = {
			bool_short = { h = 1, v = 1, q = 1, d = 1, s = 1 },
			bool_long = {
				["error-exitcode"] = 1,
				["fair-sched"] = 1,
				help = 1,
				["help-debug"] = 1,
				["help-dyn-options"] = 1,
				["leak-check"] = 1,
				quiet = 1,
				["show-leak-kinds"] = 1,
				["time-stamp"] = 1,
				["trace-children"] = 1,
				["track-fds"] = 1,
				["track-origins"] = 1,
				["undef-value-errors"] = 1,
				verbose = 1,
				version = 1,
			},
		},
		cgexec = {
			val_short = { g = 1 },
			bool_short = { h = 1 },
			bool_long = { ["cancel-sticky"] = 1, help = 1, sticky = 1 },
		},
		["systemd-inhibit"] = {
			val_long = { what = 1, who = 1, why = 1, mode = 1 },
			bool_short = { h = 1, V = 1 },
			bool_long = {
				help = 1,
				list = 1,
				["no-legend"] = 1,
				["no-pager"] = 1,
				version = 1,
			},
			abort_long = { list = 1 },
		},
		chpst = {
			val_short = {
				u = 1,
				U = 1,
				b = 1,
				e = 1,
				m = 1,
				d = 1,
				o = 1,
				p = 1,
				f = 1,
				c = 1,
				t = 1,
				n = 1,
				["/"] = 1,
				C = 1,
				l = 1,
				L = 1,
			},
			bool_short = { v = 1, P = 1, ["0"] = 1, ["1"] = 1, ["2"] = 1, V = 1 },
		},
		setuidgid = { pos_skip = 1 },
		["flatpak-spawn"] = {
			val_long = {
				directory = 1,
				env = 1,
				["env-fd"] = 1,
				["unset-env"] = 1,
				["forward-fd"] = 1,
				["sandbox-expose"] = 1,
				["sandbox-expose-ro"] = 1,
				["sandbox-expose-path"] = 1,
				["sandbox-expose-path-ro"] = 1,
				["sandbox-a11y-own-name"] = 1,
				["sandbox-flag"] = 1,
			},
			bool_short = { v = 1, h = 1 },
			bool_long = {
				host = 1,
				["clear-env"] = 1,
				["watch-bus"] = 1,
				sandbox = 1,
				["no-network"] = 1,
				["latest-version"] = 1,
				verbose = 1,
				help = 1,
			},
		},
		unbuffer = { bool_short = { p = 1 } },
		ip = {},
		direnv = {},
		mise = {},
		gdb = {},
	}
	local WRAPPER_BINS = {}
	for k in pairs(WRAPPER_SPECS) do
		WRAPPER_BINS[k] = true
	end
	local function starts_with(full, prefix)
		return prefix ~= "" and full:sub(1, #prefix) == prefix
	end
	local function ip_flag_kind(flag)
		if flag == "" then
			return nil
		end
		if flag == "4" or flag == "6" or flag == "M" or flag == "B" or flag == "0" then
			return "bool", false
		end
		if starts_with("all", flag) then
			return "bool", true
		end
		if
			starts_with("netns", flag)
			or starts_with("family", flag)
			or starts_with("batch", flag)
			or starts_with("loops", flag)
		then
			return "valued", false
		end
		if #flag >= 2 and starts_with("rcvbuf", flag) then
			return "valued", false
		end
		if
			starts_with("force", flag)
			or starts_with("brief", flag)
			or starts_with("resolve", flag)
			or (#flag >= 2 and starts_with("tshort", flag))
			or starts_with("timestamp", flag)
			or starts_with("Version", flag)
			or starts_with("statistics", flag)
			or starts_with("stats", flag)
			or starts_with("details", flag)
			or starts_with("human-readable", flag)
			or starts_with("iec", flag)
			or starts_with("json", flag)
			or starts_with("pretty", flag)
			or starts_with("oneline", flag)
			or starts_with("Numeric", flag)
			or starts_with("color", flag)
		then
			return "bool", false
		end
		return nil
	end
	local IP_NETNS_OBJS = { ne = true, net = true, netn = true, netns = true }
	local IP_EXEC_CMDS = { e = true, ex = true, exe = true, exec = true }
	local function advance_ip_netns_exec(argv, start_idx)
		local i = start_idx
		local all_ns = false
		while i <= #argv do
			local tok = argv[i]
			if type(tok) ~= "string" then
				return nil, true
			end
			if tok == "--" then
				i = i + 1
				break
			end
			local raw = tok:match("^%-%-(.+)$") or tok:match("^%-(.+)$")
			if not raw then
				break
			end
			local flag, eq = raw:match("^([^=]+)=(.*)$")
			flag = flag or raw
			local kind, is_all = ip_flag_kind(flag)
			if kind == "valued" then
				i = i + (eq ~= nil and 1 or 2)
			elseif kind == "bool" then
				if is_all then
					all_ns = true
				end
				i = i + 1
			else
				return nil, true
			end
		end
		if IP_NETNS_OBJS[argv[i]] and IP_EXEC_CMDS[argv[i + 1]] then
			local cmd_idx = all_ns and (i + 2) or (i + 3)
			if (all_ns or type(argv[i + 2]) == "string") and argv[cmd_idx] ~= nil then
				return cmd_idx, false
			end
		end
		return nil, false
	end
	local function advance_direnv_exec(argv, start_idx)
		local i = start_idx
		while i <= #argv do
			local tok = argv[i]
			if type(tok) ~= "string" then
				return nil, true
			end
			if tok == "--" then
				i = i + 1
				break
			end
			if tok == "--version" or tok == "--help" or tok == "-h" then
				return nil, false
			end
			if tok:sub(1, 1) == "-" and #tok > 1 then
				return nil, true
			end
			break
		end
		if argv[i] == "exec" and type(argv[i + 1]) == "string" and argv[i + 2] ~= nil then
			return i + 2, false
		end
		return nil, false
	end
	local MISE_GLOBAL_VAL_LONG = {
		cd = true,
		env = true,
		jobs = true,
		profile = true,
		["log-level"] = true,
		tool = true,
		shell = true,
		output = true,
	}
	local MISE_GLOBAL_BOOL_LONG = {
		quiet = true,
		verbose = true,
		yes = true,
		["no-config"] = true,
		["no-env"] = true,
		["no-hooks"] = true,
		raw = true,
		locked = true,
		silent = true,
		help = true,
		debug = true,
		trace = true,
		version = true,
		["continue-on-error"] = true,
		force = true,
		["dry-run"] = true,
		timings = true,
		timing = true,
		["no-timings"] = true,
		["no-timing"] = true,
	}
	local MISE_EXEC_VAL_LONG = {
		cd = true,
		env = true,
		jobs = true,
		profile = true,
		["log-level"] = true,
		["allow-env"] = true,
		["allow-net"] = true,
		["allow-connect-port"] = true,
		["allow-read"] = true,
		["allow-write"] = true,
		["allow-unix"] = true,
		secrets = true,
	}
	local MISE_EXEC_BOOL_LONG = {
		["deny-all"] = true,
		["deny-env"] = true,
		["deny-net"] = true,
		["deny-read"] = true,
		["deny-write"] = true,
		["deny-unix"] = true,
		["fresh-env"] = true,
		["no-deps"] = true,
		raw = true,
		["secrets-all"] = true,
		quiet = true,
		verbose = true,
		yes = true,
		["no-config"] = true,
		["no-env"] = true,
		["no-hooks"] = true,
		locked = true,
		silent = true,
		help = true,
		debug = true,
		trace = true,
	}
	local MISE_VAL_SHORT = { C = true, E = true, j = true, P = true }
	local MISE_GLOBAL_VAL_SHORT = { t = true, s = true }
	local MISE_BOOL_SHORT = { q = true, v = true, y = true, h = true }
	local MISE_GLOBAL_BOOL_SHORT = { V = true, f = true, n = true }
	local function scan_mise_short(short, allow_cmd)
		local step = 1
		for idx = 1, #short do
			local ch = short:sub(idx, idx)
			if ch == "c" then
				if allow_cmd then
					return nil, true
				end
				-- Before `exec`/`x`, `-c` is `--continue-on-error`.
			elseif MISE_VAL_SHORT[ch] or (not allow_cmd and MISE_GLOBAL_VAL_SHORT[ch]) then
				step = (idx < #short) and 1 or 2
				break
			elseif not (MISE_BOOL_SHORT[ch] or (not allow_cmd and MISE_GLOBAL_BOOL_SHORT[ch])) then
				return nil, true
			end
		end
		return step, false
	end
	local function advance_mise_exec(argv, start_idx)
		local i = start_idx
		while i <= #argv do
			local tok = argv[i]
			if type(tok) ~= "string" then
				return nil, true
			end
			if tok == "--" then
				i = i + 1
				break
			end
			if tok:sub(1, 2) == "--" then
				local raw = tok:sub(3)
				local flag, eq = raw:match("^([^=]+)=(.*)$")
				flag = flag or raw
				if MISE_GLOBAL_VAL_LONG[flag] then
					i = i + (eq ~= nil and 1 or 2)
				elseif MISE_GLOBAL_BOOL_LONG[flag] then
					i = i + 1
				else
					return nil, true
				end
			elseif tok:sub(1, 1) == "-" and #tok > 1 then
				local step, uncertain = scan_mise_short(tok:sub(2), false)
				if uncertain then
					return nil, true
				end
				i = i + step
			else
				break
			end
		end
		local sub = argv[i]
		if sub ~= "exec" and sub ~= "x" then
			return nil, false
		end
		i = i + 1
		while i <= #argv do
			local tok = argv[i]
			if type(tok) ~= "string" then
				return nil, true
			end
			if tok == "--" then
				if argv[i + 1] ~= nil then
					return i + 1, false
				end
				return nil, false
			end
			if tok:sub(1, 2) == "--" then
				local raw = tok:sub(3)
				local flag, eq = raw:match("^([^=]+)=(.*)$")
				flag = flag or raw
				if flag == "command" then
					return nil, true
				elseif MISE_EXEC_VAL_LONG[flag] then
					i = i + (eq ~= nil and 1 or 2)
				elseif MISE_EXEC_BOOL_LONG[flag] then
					i = i + 1
				else
					return nil, true
				end
			elseif tok:sub(1, 1) == "-" and #tok > 1 then
				local step, uncertain = scan_mise_short(tok:sub(2), true)
				if uncertain then
					return nil, true
				end
				i = i + step
			else
				i = i + 1
			end
		end
		return nil, false
	end
	local GDB_VAL_LONG = {
		core = true,
		exec = true,
		pid = true,
		directory = true,
		se = true,
		symbols = true,
		command = true,
		["init-command"] = true,
		["eval-command"] = true,
		["init-eval-command"] = true,
		interpreter = true,
		tty = true,
		cd = true,
		["data-directory"] = true,
		ex = true,
		ix = true,
		iex = true,
		x = true,
	}
	local GDB_BOOL_LONG = {
		nh = true,
		nx = true,
		fullname = true,
		nw = true,
		tui = true,
		dbx = true,
		q = true,
		quiet = true,
		silent = true,
		batch = true,
		["batch-silent"] = true,
		["return-child-result"] = true,
		configuration = true,
		help = true,
		version = true,
		readnow = true,
		readnever = true,
		write = true,
	}
	local GDB_VAL_SHORT = { c = true, e = true, p = true, d = true, s = true, x = true, b = true, l = true, D = true }
	local GDB_BOOL_SHORT = { q = true, w = true, h = true, v = true }
	local function advance_gdb_args(argv, start_idx)
		local i = start_idx
		while i <= #argv do
			local tok = argv[i]
			if type(tok) ~= "string" then
				return nil, true
			end
			if tok == "--args" or tok == "-args" then
				if argv[i + 1] ~= nil then
					return i + 1, false
				end
				return nil, false
			end
			if tok == "--" then
				break
			end
			-- `gdb` uses `getopt_long_only`, so long options accept both `--flag` and `-flag` (with or without `=`).
			local raw = tok:match("^%-%-(.+)$") or tok:match("^%-(.+)$")
			if raw then
				local is_double = tok:sub(1, 2) == "--"
				local eq_pos = raw:find("=", 1, true)
				local flag = eq_pos and raw:sub(1, eq_pos - 1) or raw
				if GDB_VAL_LONG[flag] then
					i = i + (eq_pos ~= nil and 1 or 2)
				elseif GDB_BOOL_LONG[flag] then
					i = i + 1
				elseif not is_double and eq_pos == nil then
					local step = 1
					for idx = 1, #raw do
						local ch = raw:sub(idx, idx)
						if GDB_VAL_SHORT[ch] then
							step = (idx < #raw) and 1 or 2
							break
						elseif not GDB_BOOL_SHORT[ch] then
							return nil, true
						end
					end
					i = i + step
				else
					return nil, true
				end
			else
				break
			end
		end
		return nil, false
	end
	local CUSTOM_ADVANCE = {
		ip = advance_ip_netns_exec,
		direnv = advance_direnv_exec,
		mise = advance_mise_exec,
		gdb = advance_gdb_args,
	}
	local AST_GREP_SUBCMDS = {
		run = true,
		scan = true,
		test = true,
		new = true,
		lsp = true,
		outline = true,
		completions = true,
		help = true,
	}
	local AST_GREP_LONG_FLAGS = {
		pattern = true,
		selector = true,
		strictness = true,
		kind = true,
		rewrite = true,
		lang = true,
		["debug-query"] = true,
		config = true,
		follow = true,
		["custom-languages"] = true,
		["no-ignore"] = true,
		stdin = true,
		globs = true,
		json = true,
		heading = true,
		color = true,
		format = true,
		["report-style"] = true,
		rule = true,
		["inline-rules"] = true,
		filter = true,
		interactive = true,
		["update-all"] = true,
		context = true,
		before = true,
		after = true,
		threads = true,
		files = true,
		["skip-snapshot-tests"] = true,
		["snapshot-dir"] = true,
		["include-metadata"] = true,
		inspect = true,
		help = true,
		version = true,
	}
	local AST_GREP_SHORT_FLAGS = {
		p = true,
		l = true,
		r = true,
		k = true,
		i = true,
		U = true,
		A = true,
		B = true,
		C = true,
		h = true,
		V = true,
	}
	local function is_ast_grep_flag(tok)
		if type(tok) ~= "string" then
			return false
		end
		if tok:sub(1, 2) == "--" then
			local name = tok:sub(3):match("^([^=]+)")
			return name ~= nil and AST_GREP_LONG_FLAGS[name] == true
		end
		if tok:sub(1, 1) == "-" and #tok > 1 then
			return AST_GREP_SHORT_FLAGS[tok:sub(2, 2)] == true
		end
		return false
	end
	local function is_ast_grep_invocation(argv, start_idx)
		local first = argv[start_idx]
		if type(first) ~= "string" then
			return false
		end
		if AST_GREP_SUBCMDS[first] or is_ast_grep_flag(first) then
			return true
		end
		if first:sub(1, 1) ~= "-" and is_ast_grep_flag(argv[start_idx + 1]) then
			return true
		end
		return false
	end
	local function gnu_long_resolve(spec, spelled)
		if not spelled or spelled == "" then
			return nil
		end
		if
			(spec.val_long and spec.val_long[spelled])
			or (spec.val2_long and spec.val2_long[spelled])
			or (spec.val3_long and spec.val3_long[spelled])
			or (spec.bool_long and spec.bool_long[spelled])
		then
			return spelled
		end
		local hit, count = nil, 0
		for _, tbl in ipairs({ spec.val_long, spec.val2_long, spec.val3_long, spec.bool_long }) do
			if tbl then
				for k in pairs(tbl) do
					if k:sub(1, #spelled) == spelled then
						hit = k
						count = count + 1
						if count > 1 then
							return nil
						end
					end
				end
			end
		end
		return count == 1 and hit or nil
	end
	local function env_long_flag_matches(flag, full)
		return flag:sub(1, 2) == "--" and #flag >= 3 and full:sub(1, #flag) == flag
	end
	local function is_env_split_token(tok)
		local long_flag = tok:match("^(%-%-[^=]+)")
		return tok == "-S" or tok:match("^%-S.") or (long_flag and env_long_flag_matches(long_flag, "--split-string"))
	end
	local function advance_wrapper_args(argv, start_idx, exe, strict)
		if exe == "coproc" then
			if argv[start_idx] == "{" then
				return start_idx + 1, false
			elseif argv[start_idx + 1] == "{" then
				return start_idx + 2, false
			end
			return start_idx, false
		end
		local custom_advance = CUSTOM_ADVANCE[exe]
		if custom_advance then
			local next_i, uncertain = custom_advance(argv, start_idx)
			return next_i or start_idx, (uncertain or next_i == nil)
		end
		if exe == "sg" and is_ast_grep_invocation(argv, start_idx) then
			return start_idx, true
		end
		local spec = WRAPPER_SPECS[exe] or {}
		if strict and spec.abort_strict then
			return start_idx, true
		end
		local i = start_idx
		local pos_left = spec.pos_skip or 0
		local seen_dd = false
		while i <= #argv do
			local tok = argv[i]
			if type(tok) ~= "string" then
				return i, true
			end
			if spec.stop_tokens and spec.stop_tokens[tok] then
				return i, strict
			end
			if not seen_dd then
				if tok == "--" then
					seen_dd = true
					i = i + 1
					if pos_left == 0 then
						break
					end
				elseif tok == "-" and spec.allow_bare_dash then
					i = i + 1
				elseif spec.env_assign and tok:match("^[A-Za-z_][A-Za-z0-9_]*=") then
					i = i + 1
				elseif exe == "env" and is_env_split_token(tok) then
					return i, strict
				elseif tok:sub(1, 2) == "--" then
					local raw_fn = tok:sub(3):match("^([^=]+)")
					local has_eq = tok:find("=", 1, true) ~= nil
					local fn = gnu_long_resolve(spec, raw_fn) or raw_fn
					if strict and fn and spec.abort_long and spec.abort_long[fn] then
						return i, true
					end
					if fn and spec.val3_long and spec.val3_long[fn] then
						i = i + (has_eq and 1 or 4)
					elseif fn and spec.val2_long and spec.val2_long[fn] then
						i = i + (has_eq and 1 or 3)
					elseif fn and spec.val_long and spec.val_long[fn] then
						i = i + (has_eq and 1 or 2)
					elseif fn and spec.bool_long and spec.bool_long[fn] then
						i = i + 1
					elseif strict then
						return i, true
					else
						i = i + 1
					end
				elseif tok:sub(1, 1) == "-" and #tok > 1 then
					local j = 2
					local step = 1
					local matched_all = true
					while j <= #tok do
						local ch = tok:sub(j, j)
						if exe == "env" and ch == "S" then
							return i, strict
						end
						if strict and spec.abort_short and spec.abort_short[ch] then
							return i, true
						end
						if spec.val_short and spec.val_short[ch] then
							step = (j < #tok) and 1 or 2
							break
						elseif spec.opt_val_short and spec.opt_val_short[ch] then
							if j < #tok then
								break
							end
							j = j + 1
						elseif spec.bool_short and spec.bool_short[ch] then
							j = j + 1
						else
							matched_all = false
							break
						end
					end
					if strict and not matched_all then
						return i, true
					end
					i = i + step
				elseif pos_left > 0 and (not spec.pos_skip_pred or spec.pos_skip_pred(tok)) then
					pos_left = pos_left - 1
					i = i + 1
				else
					break
				end
			elseif pos_left > 0 and (not spec.pos_skip_pred or spec.pos_skip_pred(tok)) then
				pos_left = pos_left - 1
				i = i + 1
			else
				break
			end
		end
		return i, false
	end
	local function argv_shell(argv)
		local i = 1
		local hops = 0
		while i <= #argv and hops < 16 do
			local b = bin_name(argv[i])
			local exe = b and b:lower():gsub("%.exe$", "") or ""
			if PS_BINS[exe] then
				return "powershell"
			elseif BASH_BINS[exe] then
				return "bash"
			elseif not WRAPPER_BINS[exe] then
				break
			end
			hops = hops + 1
			local custom_advance = CUSTOM_ADVANCE[exe]
			if custom_advance then
				local next_i = custom_advance(argv, i + 1)
				if not next_i then
					break
				end
				i = next_i
			else
				local next_i, stopped = advance_wrapper_args(argv, i + 1, exe, false)
				i = next_i
				if stopped then
					break
				end
			end
		end
		return mare.os == "windows" and "powershell" or "bash"
	end

	local function unwrap_command(argv, shell)
		local i = 1
		local hops = 0
		while i <= #argv and hops < 8 do
			local a = argv[i]
			if type(a) ~= "string" then
				return i, "", true
			end
			if a:match("^[A-Za-z_][A-Za-z0-9_]*=") then
				i = i + 1
			else
				local k = exe_key(a, shell)
				if not k or not WRAPPER_BINS[k] then
					return i, k or "", (k == nil or k == "")
				end
				hops = hops + 1
				local custom_advance = CUSTOM_ADVANCE[k]
				if custom_advance then
					local next_i, uncertain = custom_advance(argv, i + 1)
					if uncertain then
						return i, "", true
					end
					if not next_i then
						return i, k, false
					end
					i = next_i
				elseif k == "sg" and is_ast_grep_invocation(argv, i + 1) then
					return i, k, false
				else
					local next_i, uncertain = advance_wrapper_args(argv, i + 1, k, true)
					i = next_i
					if uncertain then
						return i, "", true
					end
				end
			end
		end
		if i > #argv then
			return i, "", true
		end
		local a = argv[i]
		if type(a) ~= "string" then
			return i, "", true
		end
		local k = exe_key(a, shell) or ""
		if hops >= 8 or k == "" or WRAPPER_BINS[k] then
			return i, k, true
		end
		return i, k, false
	end

	return {
		bin_name = bin_name,
		WRAPPER_BINS = WRAPPER_BINS,
		IP_NETNS_OBJS = IP_NETNS_OBJS,
		argv_shell = argv_shell,
		unwrap_command = unwrap_command,
	}
end
