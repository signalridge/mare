import { create } from 'asciinema-player';
import 'asciinema-player/dist/bundle/asciinema-player.css';

export function mountDemoPlayer(mount: HTMLElement, autoPlayOnMount = true): void {
	if (mount.dataset.playerMounted === '1') return;
	const castUrl = mount.dataset.cast;
	if (!castUrl) return;
	mount.dataset.playerMounted = '1';

	const reduce = window.matchMedia('(prefers-reduced-motion: reduce)');
	const narrow = window.matchMedia('(max-width: 640px)').matches;
	const src = narrow && mount.dataset.castMobile ? mount.dataset.castMobile : castUrl;
	const poster = mount.querySelector('.demo-poster');
	if (poster) poster.remove();

	const player = create(src, mount, {
		cols: narrow ? 72 : 116,
		rows: 26,
		fit: 'width',
		theme: 'catppuccin-mocha',
		terminalFontFamily: "'JetBrains Mono Variable', ui-monospace, SFMono-Regular, Menlo, Consolas, monospace",
		terminalLineHeight: 1.33333333,
		autoPlay: autoPlayOnMount && !reduce.matches,
		loop: true,
		preload: true,
		controls: 'auto',
		idleTimeLimit: 2.0,
		poster: 'npt:0.35',
	});

	let userPaused = !autoPlayOnMount || reduce.matches;
	let autoPausing = false;
	player.addEventListener('pause', () => {
		if (!autoPausing) userPaused = true;
	});
	player.addEventListener('play', () => {
		userPaused = false;
	});

	const pauseSafely = () => {
		autoPausing = true;
		Promise.resolve(player.pause())
			.catch(() => {})
			.finally(() => {
				autoPausing = false;
			});
	};

	reduce.addEventListener('change', () => {
		if (reduce.matches) {
			userPaused = true;
			pauseSafely();
		}
	});

	if ('IntersectionObserver' in window) {
		new IntersectionObserver(
			(entries) => {
				for (const e of entries) {
					if (e.isIntersecting) {
						if (!userPaused && !reduce.matches) {
							player.play().catch(() => {});
						}
					} else {
						pauseSafely();
					}
				}
			},
			{ threshold: 0.25 },
		).observe(mount);
	}
}
