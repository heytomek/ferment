# Runs with `brew ruby` inside the ferment-linux container (see tap-oracle.sh).
# Loads every formula and cask of the tapped corpus taps and writes one JSON
# line per package: {"name": full name, "kind": "formula"|"cask", "hash": the
# `brew info --json=v2` object} or {"name", "kind", "error"}.
require "json"
require "formulary"
require "cask/cask_loader"

out = File.open(ARGV.fetch(0), "w")
Tap.each do |tap|
  next if tap.official?

  tap.formula_files.each do |file|
    name = "#{tap.name}/#{file.basename(".rb")}"
    line = begin
      { name:, kind: "formula", hash: Formulary.factory(name).to_hash }
    rescue Exception => e # rubocop:disable Lint/RescueException
      { name:, kind: "formula", error: "#{e.class}: #{e.message.lines.first&.strip}" }
    end
    out.puts JSON.generate(line)
  end
  tap.cask_files.each do |file|
    name = "#{tap.name}/#{file.basename(".rb")}"
    line = begin
      { name:, kind: "cask", hash: Cask::CaskLoader.load(name).to_h }
    rescue Exception => e # rubocop:disable Lint/RescueException
      { name:, kind: "cask", error: "#{e.class}: #{e.message.lines.first&.strip}" }
    end
    out.puts JSON.generate(line)
  end
end
out.close
