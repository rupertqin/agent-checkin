(async () => {
    const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
    const hasExternalIframe = () =>
        Array.from(document.querySelectorAll('iframe')).some((f) => /^https?:/i.test(f.src || ''));
    if (hasExternalIframe()) return 'opened';

    const fire = (el) => {
        const r = el.getBoundingClientRect();
        const x = r.left + r.width / 2;
        const y = r.top + r.height / 2;
        const opts = {
            bubbles: true,
            cancelable: true,
            composed: true,
            view: window,
            clientX: x,
            clientY: y,
            button: 0,
            buttons: 1,
            pointerId: 1,
            pointerType: 'mouse',
            isPrimary: true,
        };
        el.dispatchEvent(new PointerEvent('pointerdown', opts));
        el.dispatchEvent(new MouseEvent('mousedown', opts));
        el.dispatchEvent(new PointerEvent('pointerup', { ...opts, buttons: 0 }));
        el.dispatchEvent(new MouseEvent('mouseup', { ...opts, buttons: 0 }));
        el.dispatchEvent(new MouseEvent('click', { ...opts, buttons: 0 }));
    };

    const findMenuItem = () =>
        Array.from(document.querySelectorAll('[role="menuitem"]')).find((e) =>
            /rewards center|奖励中心|权益中心/i.test(
                (e.innerText || '') + ' ' + (e.getAttribute('aria-label') || '')
            )
        );

    if (!findMenuItem()) {
        const findMenuButton = () =>
            document.querySelector('button[aria-label="Open user menu"]') ||
            Array.from(document.querySelectorAll('button')).find((b) =>
                /open user menu|user menu|用户菜单/i.test(b.getAttribute('aria-label') || '')
            );
        let menuBtn = findMenuButton();
        for (let i = 0; i < 60 && !menuBtn; i++) {
            await sleep(200);
            menuBtn = findMenuButton();
        }
        if (!menuBtn) return 'ERR:未找到用户菜单按钮';
        fire(menuBtn);
        for (let i = 0; i < 30 && !findMenuItem(); i++) await sleep(150);
    }

    const item = findMenuItem();
    if (!item) return 'ERR:未找到权益中心入口';
    fire(item);

    for (let i = 0; i < 30; i++) {
        if (hasExternalIframe()) return 'opened';
        await sleep(200);
    }
    return 'ERR:活动页面未加载';
})()
