// Regenerate the fixed PNG textures from the adjacent code-native SVGs.
// Use the existing workspace Sharp package via NODE_PATH; no install is needed.
const sharp = require("sharp");
const path = require("node:path");

async function main() {
    for (const name of ["notice", "help", "dropdown", "modal"]) {
        const base = path.join(__dirname, `surface-${name}`);
        await sharp(`${base}.svg`).png().toFile(`${base}.png`);
    }
}

main().catch(error => {
    console.error(error);
    process.exitCode = 1;
});
