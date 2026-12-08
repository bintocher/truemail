// Проверка общей области имён у файлов интерфейса.
// Спецификация: specs/ui-global-scope-check.md.
// Запуск: node scripts/check-ui-global-scope.js
'use strict';
const fs = require('node:fs');
const path = require('node:path');
const {Script} = require('node:vm');
const {findCollisions, scriptsFromHtml} = require('./ui-global-scope.js');

const uiDir = path.resolve(__dirname, '../apps/desktop/ui');
const windows = ['index.html', 'notify.html'];
const errors = [];
let checkedFiles = 0;

for (const window of windows) {
  const html = fs.readFileSync(path.join(uiDir, window), 'utf8');
  const files = [];
  for (const src of scriptsFromHtml(html)) {
    const file = path.resolve(uiDir, src);
    const relative = path.relative(uiDir, file);
    if (path.isAbsolute(relative) || relative === '..' || relative.startsWith(`..${path.sep}`)) {
      errors.push(`${window}: путь к файлу выходит из каталога интерфейса (${src})`);
      continue;
    }
    const filename = `apps/desktop/ui/${src}`;
    try {
      const text = fs.readFileSync(file, 'utf8');
      new Script(text, {filename});
      files.push({path: filename, text});
      checkedFiles++;
    } catch (error) {
      errors.push(`${window}: ${filename} - ${error.message}`);
    }
  }
  for (const item of findCollisions(files)) {
    errors.push(`${window}: ${item.name} объявлено в ${item.first} и ${item.second}`);
  }
}

if (errors.length) {
  console.error('Ошибка файлов интерфейса. Браузер может пропустить выполнение файла.');
  for (const error of errors) console.error(`  ${error}`);
  process.exit(1);
}

console.log(`Проверено подключений файлов интерфейса в двух окнах: ${checkedFiles}`);
console.log('Столкновений имён в общей области нет.');
