// Called by ui_preview --phone-ways. Only the status response is scripted.
// The browser renders the same HTML, CSS, JavaScript and accessible names as a phone.
'use strict';
const { chromium } = require('playwright');
const path = require('node:path');

async function draw(out, sample, theme, scales, json, prefix, html) {
  const ways = JSON.parse(json).delay?.ways;
  if (prefix === 'phone-ways' && !ways?.options.length) throw new Error(`${sample} has no connection choices`);
  const assets = path.join(__dirname, '../src/phone_page');
  const browser = await chromium.launch({ channel: process.env.PHONE_PREVIEW_CHANNEL });
  try {
    for (const percent of scales.split(',').map(Number)) {
      const page = await browser.newPage({
        viewport: { width: 390, height: 844 }, deviceScaleFactor: percent / 100,
        colorScheme: theme === 'dark' ? 'dark' : 'light', forcedColors: theme === 'contrast' ? 'active' : 'none',
      });
      await page.route('**/*', route => {
        switch (new URL(route.request().url()).pathname) {
          case '/r/preview/': return route.fulfill({ contentType: 'text/html', body: html });
          case '/r/preview/app.js': return route.fulfill({ contentType: 'text/javascript', path: path.join(assets, 'app.js') });
          case '/phone/status': return route.fulfill({ contentType: 'application/json', body: json });
          default: return route.abort();
        }
      });
      await page.goto('http://phone.test/r/preview/');
      if (prefix === 'phone-page') {
        await page.locator('#places button').first().waitFor();
        await page.screenshot({ fullPage: true, path: path.join(out, `${prefix}-${sample}.${theme}.${percent}.png`) });
        await page.close();
        continue;
      }
      const choices = page.locator('#ways');
      for (const option of ways.options) {
        await choices.getByRole('button', { name: option.spoken, exact: true }).waitFor();
      }
      await choices.screenshot({ path: path.join(out, `phone-ways-${sample}.${theme}.${percent}.png`) });
      await page.close();
    }
  } finally {
    await browser.close();
  }
}
draw(...process.argv.slice(2)).catch(error => { console.error(error); process.exitCode = 1; });
