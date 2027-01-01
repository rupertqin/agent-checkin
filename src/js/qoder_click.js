(async () => {
    // 兼容原生 button、role="button"、链接按钮以及 Shadow DOM 内的按钮。
    const collect = (root, out = []) => {
        out.push(...root.querySelectorAll('button, [role="button"], a, input[type="button"], [class*="btn"], [class*="button"]'));
        for (const el of root.querySelectorAll('*')) {
            if (el.shadowRoot) collect(el.shadowRoot, out);
        }
        return out;
    };
    const btns = collect(document);
    const labels = (x) => ((x.innerText || x.getAttribute('aria-label') || x.getAttribute('value') || x.value || x.textContent || '')).trim();
    const eligible = (x) =>
        !x.disabled &&
        x.getAttribute('aria-disabled') !== 'true' &&
        !/已领取|claimed/i.test(labels(x));

    // 精确文案优先，其次兼容「立即领取 100 积分 / 领取奖励 / 签到领取 / Claim reward」等变体。
    const exact = btns.find((x) => /^(立即领取|领取|claim|claim now)$/i.test(labels(x)) && eligible(x));
    if (exact) { exact.click(); return 'clicked'; }

    const loose = btns.find((x) =>
        eligible(x) &&
        /(立即领取|领取奖励|领取积分|签到领取|每日签到|claim\s*(now|reward|daily|credits)?)/i.test(labels(x))
    );
    if (loose) { loose.click(); return 'clicked'; }

    return 'DIAG:' + JSON.stringify({
        buttons: btns.map(labels).filter(Boolean).slice(0, 30),
        text: (document.body ? document.body.innerText : '').slice(0, 500),
    });
})()
