fx_version 'cerulean'
game 'gta5'
lua54 'yes'

description 'In-game check for MySQL (oxmysql style), .sql import and data_file on AmericasM'

dependency 'oxmysql'

server_scripts {
    '@oxmysql/lib/MySQL.lua',
    'server.lua',
}
client_script 'client.lua'

files { 'data/*.meta' }
data_file 'VEHICLE_METADATA_FILE' 'data/vehicles.meta'
data_file 'HANDLING_FILE' 'data/handling.meta'
