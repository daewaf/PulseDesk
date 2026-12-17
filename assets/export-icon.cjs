// Optional artwork rebuild. Run "node assets/export-icon.cjs" with playwright-core and Edge.
const { chromium } = require(process.env.PLAYWRIGHT_CORE || 'playwright-core');
const fs = require('node:fs');
const path = require('node:path');
const asset = ext => path.join(__dirname, 'PulseDesk.' + ext);

async function main() {
  const browser = await chromium.launch({ channel: 'msedge', headless: true });
  try {
    const page = await browser.newPage();
    const svg = fs.readFileSync(asset('svg'), 'base64');
    const frames = await page.evaluate(async data => {
      const art = new Image();
      art.src = 'data:image/svg+xml;base64,' + data;
      await art.decode();
      return [16, 20, 24, 28, 32, 36, 40, 48, 56, 64, 72, 80, 96, 128, 256].map(size => {
        const canvas = document.createElement('canvas');
        canvas.width = canvas.height = size;
        const ctx = canvas.getContext('2d');
        ctx.drawImage(art, 0, 0, size, size);
        return { size, png: canvas.toDataURL('image/png').split(',')[1] };
      });
    }, svg);
    // ICO directory, followed by a PNG frame for each Windows display scale.
    const header = Buffer.alloc(6 + 16 * frames.length);
    header.writeUInt16LE(1, 2);
    header.writeUInt16LE(frames.length, 4);
    let offset = header.length;
    const images = frames.map(({ size, png }, i) => {
      const data = Buffer.from(png, 'base64');
      const pos = 6 + 16 * i;
      header[pos] = header[pos + 1] = size % 256;
      header.writeUInt16LE(1, pos + 4);
      header.writeUInt16LE(32, pos + 6);
      header.writeUInt32LE(data.length, pos + 8);
      header.writeUInt32LE(offset, pos + 12);
      offset += data.length;
      return data;
    });
    fs.writeFileSync(asset('ico'), Buffer.concat([header, ...images]));
  } finally {
    await browser.close();
  }
}
main().catch(err => {
  console.error(err);
  process.exitCode = 1;
});
