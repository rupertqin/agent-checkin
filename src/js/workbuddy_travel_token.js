(async () => {
    try {
        const t = await window.__wbInvoke('auth:getToken');
        if (typeof t === 'string') return t.trim();
        if (t && typeof t === 'object') {
            return String(t.accessToken || t.access_token || t.token || '').trim();
        }
        return '';
    } catch (e) {
        return '';
    }
})()
