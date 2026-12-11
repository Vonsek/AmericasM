fx_version 'cerulean'
game 'gta5'
lua54 'yes'
author 'sample'
description 'Import test'
version '1.0.0'
shared_script 'config.lua'
client_scripts { 'client/*.lua' }
server_scripts { '@oxmysql/lib/MySQL.lua', 'server/main.lua' }
ui_page 'html/index.html'
files { 'html/index.html', 'html/app.js' }
dependencies { 'oxmysql' }
