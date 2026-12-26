// Packs Fig's descriptions of commands into the one file the server reads.
//
//   node pack.mjs <the package's build folder> <the file to write>
//
// The file is a line of JSON, `[[name, bytes], ...]` in order of name, then each command as
// deflated JSON, one after another. A command is
//   [names, description, subcommands, options, arguments]
// an option is
//   [names, description, arguments, whether subcommands take it too]
// and an argument is
//   ["f" for a file, "d" for a folder or "", the words it can be, whether it can be left out,
//    whether it repeats, whether it is a command]
import { readdirSync, writeFileSync } from 'node:fs'
import { join } from 'node:path'
import { pathToFileURL } from 'node:url'
import { deflateRawSync } from 'node:zlib'

const [folder, output] = process.argv.slice(2)

const list = value => (value == null ? [] : Array.isArray(value) ? value : [value])
const isWord = word => typeof word === 'string' && /^[\w@%+=:,./-]+$/.test(word)
const words = value => list(value).filter(isWord)
const flag = value => (value ? 1 : 0)

// The first sentence, on one line.
const said = text =>
  typeof text === 'string'
    ? Array.from(text.replace(/\s+/g, ' ').trim().split(/(?<=\.) /)[0]).slice(0, 160).join('')
    : ''

const packArguments = value =>
  list(value)
    .slice(0, 6)
    .map(argument => {
      const templates = [
        ...list(argument.template),
        ...list(argument.generators).flatMap(generator => list(generator?.template)),
      ]
      const kind = templates.includes('filepaths') ? 'f' : templates.includes('folders') ? 'd' : ''
      const choices = list(argument.suggestions).flatMap(suggestion =>
        words(typeof suggestion === 'string' ? suggestion : suggestion?.name).slice(0, 1),
      )
      return [
        kind,
        [...new Set(choices)].slice(0, 80),
        flag(argument.isOptional),
        flag(argument.isVariadic),
        flag(argument.isCommand),
      ]
    })

// `docker compose` is described where `docker-compose` is. Those in folders, which are the
// services of `aws` and the like, would be most of the file.
const load = async name => {
  if (typeof name !== 'string' || name.includes('/')) return {}
  const found = await import(pathToFileURL(join(folder, `${name}.js`))).catch(() => ({}))
  return typeof found.default === 'object' ? found.default : {}
}

const follow = async (command, depth) => {
  if (depth > 5) return command
  const { name, description, loadSpec, ...own } = command
  const whole = { ...(await load(loadSpec)), ...own, name, description }
  const children = list(whole.subcommands).filter(Boolean)
  return { ...whole, subcommands: await Promise.all(children.map(child => follow(child, depth + 1))) }
}

const packCommand = (command, depth) => [
  words(command.name),
  said(command.description),
  depth > 5
    ? []
    : list(command.subcommands)
        .filter(child => child && !child.hidden && words(child.name).length)
        .map(child => packCommand(child, depth + 1)),
  list(command.options)
    .filter(option => option && !option.hidden && words(option.name).length)
    .map(option => [
      words(option.name),
      said(option.description),
      packArguments(option.args),
      flag(option.isPersistent),
    ]),
  packArguments(command.args),
]

// Fig asks the shell which folders there are, which leaves nothing to pack.
const FOLDERS = ['cd', 'pushd']

const packed = []
for (const file of readdirSync(folder)) {
  const name = file.replace(/\.js$/, '')
  // Folders hold parts of other commands, and `-` and `index` are not commands.
  if (name === file || name === 'index' || !/^[\w][\w.+-]*$/.test(name)) continue
  const { default: command } = await import(pathToFileURL(join(folder, file)))
  if (!command || typeof command !== 'object') continue
  if (FOLDERS.includes(name)) command.args = { template: 'folders' }
  packed.push([name, deflateRawSync(JSON.stringify(packCommand(await follow(command, 0), 0)), { level: 9 })])
}
packed.sort(([a], [b]) => (a < b ? -1 : 1))
const index = JSON.stringify(packed.map(([name, bytes]) => [name, bytes.length]))
writeFileSync(output, Buffer.concat([Buffer.from(index + '\n'), ...packed.map(([, bytes]) => bytes)]))
console.log(`${packed.length} commands`)
process.exit(0)
