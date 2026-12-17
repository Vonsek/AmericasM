-- In-game check of the illenium-appearance / fivem-appearance exports AmericasM provides.
-- Written like a FiveM resource on purpose: the server converts this manifest on start.
fx_version 'cerulean'
game 'gta5'
lua54 'yes'

author 'AmericasM'
description 'Calls illenium-appearance the way qb-clothing style scripts do: /ac look, /ac top, /ac menu, /ac save'
version '1.0.0'

dependency 'illenium-appearance'
client_script 'client.lua'
server_script 'server.lua'
