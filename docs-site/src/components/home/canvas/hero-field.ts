import { mountCanvasLoop } from './runtime';

interface FiberNode {
	nx: number;
	ny: number;
	phase: number;
	speed: number;
	coral: boolean;
}

const FIBER_NODES: FiberNode[] = [
	{ nx: 0.16, ny: 0.2, phase: 0.2, speed: 0.35, coral: false },
	{ nx: 0.29, ny: 0.13, phase: 1.4, speed: 0.28, coral: true },
	{ nx: 0.44, ny: 0.18, phase: 2.6, speed: 0.31, coral: false },
	{ nx: 0.62, ny: 0.14, phase: 0.9, speed: 0.26, coral: false },
	{ nx: 0.78, ny: 0.21, phase: 2.1, speed: 0.33, coral: true },
	{ nx: 0.87, ny: 0.34, phase: 3.7, speed: 0.25, coral: false },
	{ nx: 0.12, ny: 0.36, phase: 4.3, speed: 0.29, coral: false },
];

const FIBER_EDGES: Array<[number, number]> = [
	[0, 1],
	[1, 2],
	[2, 3],
	[3, 4],
	[4, 5],
	[6, 0],
];

export function initHeroField(host: HTMLElement, canvas: HTMLCanvasElement): () => void {
	return mountCanvasLoop({
		host,
		canvas,
		draw: ({ ctx, width, height, time, light, pointer }) => {
			ctx.clearRect(0, 0, width, height);

			const fieldHeight = Math.min(height, 640);
			const spacing = width < 640 ? 38 : 34;
			const cols = Math.floor(width / spacing);
			const rows = Math.floor(fieldHeight / spacing);
			const offsetX = (width - cols * spacing) * 0.5;
			const offsetY = 26;

			const violet = light ? '76, 80, 212' : '127, 131, 245';
			const coral = light ? '194, 79, 59' : '245, 157, 136';
			const baseDot = light ? '20, 22, 36' : '178, 183, 209';

			// Subtle magnetic dot matrix fading smoothly toward the terminal stage.
			const influenceRadius = 185;
			const influenceSq = influenceRadius * influenceRadius;

			for (let r = 0; r <= rows; r++) {
				const gy = offsetY + r * spacing;
				const verticalFade = Math.max(0, 1 - gy / fieldHeight);
				if (verticalFade <= 0.02) continue;

				for (let c = 0; c <= cols; c++) {
					const gx = offsetX + c * spacing;
					const edgeFade = Math.sin(((c + 0.5) / (cols + 1)) * Math.PI);
					let dx = 0;
					let dy = 0;
					let boost = 0;

					if (pointer.strength > 0.01) {
						const vx = pointer.x - gx;
						const vy = pointer.y - gy;
						const d2 = vx * vx + vy * vy;
						if (d2 < influenceSq && d2 > 1) {
							const dist = Math.sqrt(d2);
							const falloff = 1 - dist / influenceRadius;
							const pull = falloff * falloff * 5.5 * pointer.strength;
							dx = (vx / dist) * pull;
							dy = (vy / dist) * pull;
							boost = falloff * pointer.strength;
						}
					}

					const wave = 0.5 + 0.5 * Math.sin(time * 0.9 + c * 0.45 + r * 0.55);
					const alpha = (0.045 + wave * 0.045 + boost * 0.24) * verticalFade * (0.45 + 0.55 * edgeFade);
					const radius = 1 + boost * 1.15;

					ctx.fillStyle = boost > 0.18 ? `rgba(${violet}, ${alpha.toFixed(3)})` : `rgba(${baseDot}, ${alpha.toFixed(3)})`;
					ctx.beginPath();
					ctx.arc(gx + dx, gy + dy, radius, 0, Math.PI * 2);
					ctx.fill();
				}
			}

			// Sparse fiber constellation nodes in the upper Lunar Dusk horizon.
			const pts = FIBER_NODES.map((n) => {
				const px = n.nx * width + Math.sin(time * n.speed + n.phase) * 9;
				const py = n.ny * fieldHeight + Math.cos(time * n.speed * 0.9 + n.phase) * 6;
				return { x: px, y: py, coral: n.coral, phase: n.phase };
			});

			ctx.lineWidth = 1;
			for (let i = 0; i < FIBER_EDGES.length; i++) {
				const [aIdx, bIdx] = FIBER_EDGES[i];
				const a = pts[aIdx];
				const b = pts[bIdx];
				const edgeAlpha = light ? 0.1 : 0.14;
				ctx.strokeStyle = `rgba(${violet}, ${edgeAlpha})`;
				ctx.beginPath();
				ctx.moveTo(a.x, a.y);
				ctx.lineTo(b.x, b.y);
				ctx.stroke();

				// Travelling fiber pulse along each edge.
				const t = (time * 0.22 + i * 0.19) % 1;
				const tx = a.x + (b.x - a.x) * t;
				const ty = a.y + (b.y - a.y) * t;
				const pulseColor = i % 3 === 1 ? coral : violet;
				ctx.fillStyle = `rgba(${pulseColor}, ${light ? 0.36 : 0.48})`;
				ctx.beginPath();
				ctx.arc(tx, ty, 1.8, 0, Math.PI * 2);
				ctx.fill();
			}

			for (const p of pts) {
				const color = p.coral ? coral : violet;
				const haloAlpha = light ? 0.12 : 0.18;
				ctx.fillStyle = `rgba(${color}, ${haloAlpha})`;
				ctx.beginPath();
				ctx.arc(p.x, p.y, 5.5, 0, Math.PI * 2);
				ctx.fill();

				ctx.fillStyle = `rgba(${color}, ${light ? 0.48 : 0.62})`;
				ctx.beginPath();
				ctx.arc(p.x, p.y, 2, 0, Math.PI * 2);
				ctx.fill();
			}
		},
	});
}
