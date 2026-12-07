#!/bin/sh
# An example agent. Once a minute it asks the model for one sentence and keeps
# the last answer in its state directory, /var/lib/omnia-agent/hello. That
# directory is all it can write, and the model's socket is all it can reach:
# the model server knows it by its user, omnia-agent-hello, and holds it to
# the budget in agent.toml.
while :; do
	if curl -sf --unix-socket "$OMNIA_MODEL_SOCKET" http://model/completion \
		-d '{"prompt":"Write one short sentence about the sea.","n_predict":24}' \
		-o "$STATE_DIRECTORY/last.json.tmp"; then
		mv "$STATE_DIRECTORY/last.json.tmp" "$STATE_DIRECTORY/last.json"
	fi
	sleep "${HELLO_EVERY:-60}"
done
