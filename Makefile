.PHONY: run test bench docker

run:
	cargo test --locked
	cargo run --release --locked -- evaluate --num-bonds 10000

test:
	cargo test --locked

bench:
	cargo run --release --locked -- evaluate --num-bonds 50000

docker:
	docker build -t yubi-bond-engine .
	docker run --rm yubi-bond-engine
