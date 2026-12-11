-- Shipped like a FiveM resource's install SQL; AmericasM imports it on the first start.
CREATE TABLE IF NOT EXISTS `fivemcheck_visits` (
  `id` int(11) NOT NULL AUTO_INCREMENT,
  `player` varchar(60) NOT NULL,
  `visited_at` timestamp NOT NULL DEFAULT current_timestamp(),
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4;

CREATE TABLE IF NOT EXISTS `fivemcheck_greetings` (
  `lang` varchar(5) NOT NULL,
  `text` varchar(100) NOT NULL,
  PRIMARY KEY (`lang`)
);
INSERT INTO `fivemcheck_greetings` (`lang`, `text`) VALUES ('en', 'Hello from MySQL'), ('sv', 'Hej från MySQL');
