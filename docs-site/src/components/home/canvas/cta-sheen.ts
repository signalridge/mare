import { mountCanvasLoop } from './runtime';

export function initCtaSheen(host: HTMLElement, canvas: HTMLCanvasElement): () => void {
	return mountCanvasLoop({
		host,
		canvas,
		draw: ({ ctx, width, height, time, light, pointer }) => {
			ctx.clearRect(0, 0, width, height);

			const violet = light ? '76, 80, 212' : '127, 131, 245';
			const coral = light ? '194, 79, 59' : '245, 157, 136';

			// Ambient Lunar Dusk horizon drift behind the install card.
			const idleX = width * (0.5 + 0.22 * Math.sin(time * 0.35));
			const idleY = height * (0.28 + 0.14 * Math.cos(time * 0.28));

			const focusX = idleX + (pointer.x - idleX) * pointer.strength;
			const focusY = idleY + (pointer.y - idleY) * pointer.strength;

			const primaryRadius = Math.max(width, height) * 0.62;
			const primaryAlpha = (light ? 0.075 : 0.12) + pointer.strength * (light ? 0.045 : 0.07);
			const primaryGrad = ctx.createRadialGradient(focusX, focusY, 0, focusX, focusY, primaryRadius);
			primaryGrad.addColorStop(0, `rgba(${violet}, ${primaryAlpha.toFixed(3)})`);
			primaryGrad.addColorStop(0.55, `rgba(${violet}, ${(primaryAlpha * 0.32).toFixed(3)})`);
			primaryGrad.addColorStop(1, `rgba(${violet}, 0)`);
			ctx.fillStyle = primaryGrad;
			ctx.fillRect(0, 0, width, height);

			// Secondary warm coral counterbalance.
			const coralX = width * (0.82 - 0.12 * Math.cos(time * 0.27));
			const coralY = height * 0.18;
			const coralRadius = Math.max(width, height) * 0.48;
			const coralAlpha = light ? 0.045 : 0.075;
			const coralGrad = ctx.createRadialGradient(coralX, coralY, 0, coralX, coralY, coralRadius);
			coralGrad.addColorStop(0, `rgba(${coral}, ${coralAlpha.toFixed(3)})`);
			coralGrad.addColorStop(1, `rgba(${coral}, 0)`);
			ctx.fillStyle = coralGrad;
			ctx.fillRect(0, 0, width, height);
		},
	});
}
