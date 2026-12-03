export interface CanvasPointer {
	x: number;
	y: number;
	targetX: number;
	targetY: number;
	active: boolean;
	strength: number;
}

export interface CanvasFrameState {
	ctx: CanvasRenderingContext2D;
	width: number;
	height: number;
	dpr: number;
	time: number;
	dt: number;
	light: boolean;
	pointer: CanvasPointer;
}

export interface CanvasMountOptions {
	host: HTMLElement;
	canvas: HTMLCanvasElement;
	pointerTarget?: HTMLElement;
	onResize?: (width: number, height: number) => void;
	draw: (state: CanvasFrameState) => void;
}

export function mountCanvasLoop(options: CanvasMountOptions): () => void {
	const { host, canvas, onResize, draw } = options;
	const pointerTarget = options.pointerTarget ?? host;

	canvas.setAttribute('aria-hidden', 'true');
	const ctx = canvas.getContext('2d');
	if (!ctx) return () => {};

	const reduceQuery = window.matchMedia('(prefers-reduced-motion: reduce)');
	let isLight = document.documentElement.dataset.theme === 'light';
	let width = 0;
	let height = 0;
	let dpr = 1;
	let inView = false;
	let destroyed = false;
	let rafId = 0;
	let lastNow = 0;
	let elapsed = 0;

	const pointer: CanvasPointer = {
		x: 0,
		y: 0,
		targetX: 0,
		targetY: 0,
		active: false,
		strength: 0,
	};

	const resize = (nextW: number, nextH: number) => {
		if (nextW <= 0 || nextH <= 0) return;
		width = nextW;
		height = nextH;
		dpr = Math.min(window.devicePixelRatio || 1, 2);
		canvas.width = Math.max(1, Math.round(width * dpr));
		canvas.height = Math.max(1, Math.round(height * dpr));
		ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
		if (!pointer.active && pointer.x === 0 && pointer.y === 0) {
			pointer.x = width * 0.5;
			pointer.y = height * 0.45;
			pointer.targetX = pointer.x;
			pointer.targetY = pointer.y;
		}
		onResize?.(width, height);
	};

	const stop = () => {
		if (rafId !== 0) {
			cancelAnimationFrame(rafId);
			rafId = 0;
		}
		lastNow = 0;
	};

	const tick = (now: number) => {
		rafId = 0;
		if (destroyed || reduceQuery.matches || !inView || document.hidden || width <= 0 || height <= 0) {
			lastNow = 0;
			return;
		}

		const dt = lastNow === 0 ? 1 / 60 : Math.min((now - lastNow) / 1000, 0.05);
		lastNow = now;
		elapsed += dt;

		const ease = 1 - Math.exp(-dt * 8);
		pointer.x += (pointer.targetX - pointer.x) * ease;
		pointer.y += (pointer.targetY - pointer.y) * ease;
		pointer.strength += ((pointer.active ? 1 : 0) - pointer.strength) * (1 - Math.exp(-dt * 5));

		draw({
			ctx,
			width,
			height,
			dpr,
			time: elapsed,
			dt,
			light: isLight,
			pointer,
		});

		if (!destroyed && !reduceQuery.matches && inView && !document.hidden) {
			rafId = requestAnimationFrame(tick);
		}
	};

	const syncRunning = () => {
		if (destroyed || reduceQuery.matches || !inView || document.hidden || width <= 0 || height <= 0) {
			stop();
			if (reduceQuery.matches && width > 0 && height > 0) {
				ctx.clearRect(0, 0, width, height);
			}
			return;
		}
		if (rafId === 0) {
			lastNow = 0;
			rafId = requestAnimationFrame(tick);
		}
	};

	const ro = new ResizeObserver((entries) => {
		for (const entry of entries) {
			const rect = entry.contentRect;
			resize(rect.width, rect.height);
		}
		syncRunning();
	});
	ro.observe(host);

	const initialRect = host.getBoundingClientRect();
	resize(initialRect.width, initialRect.height);

	const io = new IntersectionObserver(
		(entries) => {
			for (const entry of entries) {
				if (entry.target === host) {
					inView = entry.isIntersecting;
				}
			}
			syncRunning();
		},
		{ threshold: 0.01 },
	);
	io.observe(host);

	const themeObserver = new MutationObserver(() => {
		isLight = document.documentElement.dataset.theme === 'light';
	});
	themeObserver.observe(document.documentElement, {
		attributes: true,
		attributeFilter: ['data-theme'],
	});

	const onPointerMove = (e: PointerEvent) => {
		const rect = host.getBoundingClientRect();
		pointer.targetX = e.clientX - rect.left;
		pointer.targetY = e.clientY - rect.top;
		pointer.active = true;
	};

	const onPointerLeave = () => {
		pointer.active = false;
	};

	pointerTarget.addEventListener('pointermove', onPointerMove, { passive: true });
	pointerTarget.addEventListener('pointerleave', onPointerLeave, { passive: true });
	document.addEventListener('visibilitychange', syncRunning);
	reduceQuery.addEventListener('change', syncRunning);

	return () => {
		destroyed = true;
		stop();
		ro.disconnect();
		io.disconnect();
		themeObserver.disconnect();
		pointerTarget.removeEventListener('pointermove', onPointerMove);
		pointerTarget.removeEventListener('pointerleave', onPointerLeave);
		document.removeEventListener('visibilitychange', syncRunning);
		reduceQuery.removeEventListener('change', syncRunning);
	};
}
