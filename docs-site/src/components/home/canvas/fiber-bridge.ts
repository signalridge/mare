import { mountCanvasLoop } from './runtime';

// Normalized coordinates against docs/assets/diagrams/architecture.svg (960 x 568).
const SVG_W = 960;
const SVG_H = 568;

interface FiberLane {
	xNorm: number;
	yStartNorm: number;
	yEndNorm: number;
	speed: number;
	phase: number;
	reverse: boolean;
	coral: boolean;
}

const VERTICAL_LANES: FiberLane[] = [
	// Frontends <-> Plugins
	{ xNorm: 210 / SVG_W, yStartNorm: 126 / SVG_H, yEndNorm: 156 / SVG_H, speed: 0.72, phase: 0.0, reverse: false, coral: false },
	{ xNorm: 750 / SVG_W, yStartNorm: 126 / SVG_H, yEndNorm: 156 / SVG_H, speed: 0.72, phase: 0.48, reverse: true, coral: false },
	// Plugins <-> Public Lua API
	{ xNorm: 210 / SVG_W, yStartNorm: 270 / SVG_H, yEndNorm: 300 / SVG_H, speed: 0.78, phase: 0.24, reverse: false, coral: false },
	{ xNorm: 750 / SVG_W, yStartNorm: 270 / SVG_H, yEndNorm: 300 / SVG_H, speed: 0.78, phase: 0.72, reverse: true, coral: false },
	// Public Lua API <-> Rust Core Kernel
	{ xNorm: 210 / SVG_W, yStartNorm: 406 / SVG_H, yEndNorm: 436 / SVG_H, speed: 0.68, phase: 0.12, reverse: false, coral: true },
	{ xNorm: 750 / SVG_W, yStartNorm: 406 / SVG_H, yEndNorm: 436 / SVG_H, speed: 0.68, phase: 0.62, reverse: true, coral: true },
];

const BUS_TRACKS = [
	{ yNorm: 141 / SVG_H, coral: false, speed: 0.16, phase: 0.1 },
	{ yNorm: 285 / SVG_H, coral: false, speed: 0.18, phase: 0.55 },
	{ yNorm: 421 / SVG_H, coral: true, speed: 0.15, phase: 0.32 },
];

export function initFiberBridge(host: HTMLElement, canvas: HTMLCanvasElement): () => void {
	const svgEl = host.querySelector<SVGSVGElement>('svg');

	return mountCanvasLoop({
		host,
		canvas,
		draw: ({ ctx, width, height, time, light, pointer }) => {
			ctx.clearRect(0, 0, width, height);

			let originX = 0;
			let originY = 0;
			let drawW = width;
			let drawH = height;

			if (svgEl) {
				const hostRect = host.getBoundingClientRect();
				const svgRect = svgEl.getBoundingClientRect();
				originX = svgRect.left - hostRect.left;
				originY = svgRect.top - hostRect.top;
				drawW = svgRect.width;
				drawH = svgRect.height;
			}
			if (drawW <= 0 || drawH <= 0) return;

			const violet = light ? '82, 86, 212' : '160, 164, 255';
			const coral = light ? '196, 79, 53' : '255, 163, 143';

			// Subtle pointer aura across the architectural diagram.
			if (pointer.strength > 0.02) {
				const grad = ctx.createRadialGradient(pointer.x, pointer.y, 0, pointer.x, pointer.y, 160);
				grad.addColorStop(0, `rgba(${violet}, ${(0.08 * pointer.strength).toFixed(3)})`);
				grad.addColorStop(1, `rgba(${violet}, 0)`);
				ctx.fillStyle = grad;
				ctx.fillRect(0, 0, width, height);
			}

			// Horizontal Cordis / binding packet pulses between left & right fiber columns.
			for (const track of BUS_TRACKS) {
				const x0 = originX + (210 / SVG_W) * drawW;
				const x1 = originX + (750 / SVG_W) * drawW;
				const y = originY + track.yNorm * drawH;
				const rgb = track.coral ? coral : violet;

				const prog = (time * track.speed + track.phase) % 1;
				const px = x0 + (x1 - x0) * prog;
				const fade = Math.sin(prog * Math.PI);

				const glow = ctx.createRadialGradient(px, y, 0, px, y, 12);
				glow.addColorStop(0, `rgba(${rgb}, ${(0.34 * fade).toFixed(3)})`);
				glow.addColorStop(1, `rgba(${rgb}, 0)`);
				ctx.fillStyle = glow;
				ctx.beginPath();
				ctx.arc(px, y, 12, 0, Math.PI * 2);
				ctx.fill();

				ctx.fillStyle = `rgba(${rgb}, ${(0.82 * fade).toFixed(3)})`;
				ctx.beginPath();
				ctx.arc(px, y, 2.2, 0, Math.PI * 2);
				ctx.fill();
			}

			// Vertical layer-bridge packet pulses (Frontends <-> Lua Plugins <-> Rust Core).
			for (const lane of VERTICAL_LANES) {
				const x = originX + lane.xNorm * drawW;
				const y0 = originY + lane.yStartNorm * drawH;
				const y1 = originY + lane.yEndNorm * drawH;
				const rgb = lane.coral ? coral : violet;

				const raw = (time * lane.speed + lane.phase) % 1;
				const t = lane.reverse ? 1 - raw : raw;
				const py = y0 + (y1 - y0) * t;
				const fade = Math.sin(raw * Math.PI);

				const prox =
					pointer.strength > 0.02
						? Math.max(0, 1 - Math.hypot(pointer.x - x, pointer.y - py) / 140) * pointer.strength
						: 0;
				const radius = 2.6 + prox * 1.4;

				const halo = ctx.createRadialGradient(x, py, 0, x, py, 10 + prox * 6);
				halo.addColorStop(0, `rgba(${rgb}, ${((0.4 + prox * 0.25) * fade).toFixed(3)})`);
				halo.addColorStop(1, `rgba(${rgb}, 0)`);
				ctx.fillStyle = halo;
				ctx.beginPath();
				ctx.arc(x, py, 10 + prox * 6, 0, Math.PI * 2);
				ctx.fill();

				ctx.fillStyle = `rgba(${rgb}, ${(0.92 * fade).toFixed(3)})`;
				ctx.beginPath();
				ctx.arc(x, py, radius, 0, Math.PI * 2);
				ctx.fill();
			}
		},
	});
}
